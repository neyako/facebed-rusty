use crate::cookies::CookieJar;
use crate::error::{FacebedError, FacebedResult};
use crate::jq;
use crate::parsers::reels;
use crate::parsers::util::b64_decode_ascii;
use crate::ttl_map::TtlMap;
use crate::url_clean::{ensure_absolute, is_facebook_media_host, is_facebook_page_host};
use regex::Regex;
use reqwest::{Client, RequestBuilder};
use scraper::{Html, Selector};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::LazyLock;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use url::Url;

tokio::task_local! {
    /// When set, [`Fetcher::fetch`] uses this account index (modulo account count)
    /// instead of the primary account, or no cookies at all for `None` (guest).
    /// Set per attempt by the account race in `routes::scrape_with_accounts`.
    pub static ACCOUNT_OVERRIDE: Option<usize>;
    pub static RESPONSE_DEADLINE: Instant;
    /// Accounts this request's share lookup already penalized, so the scrape
    /// that follows does not count the same block twice.
    pub static PENALIZED_ACCOUNTS: Vec<usize>;
}

/// Whether the current attempt reads as guest, i.e. without cookies.
pub fn is_guest() -> bool {
    matches!(ACCOUNT_OVERRIDE.try_with(|index| *index), Ok(None))
}

pub struct Fetcher {
    client: Client,
    cookies: Arc<arc_swap::ArcSwap<CookieJar>>,
    media_size_cache: Mutex<TtlMap<Option<u64>>>,
    distrust_estimates: AtomicBool,
    profile_cache: Mutex<TtlMap<Option<String>>>,
    pub page_bytes_in_flight: Arc<AtomicUsize>,
}

pub enum EarlyFetch<T> {
    Early(T),
    Full(FetchedPage),
}

pub struct FetchedPage {
    pub url: String,
    pub html: String,
    document: Html,
    partial: bool,
    deadline_cut: bool,
    json_blocks: OnceLock<Vec<JsonBlockText>>,
}

#[derive(Debug, Clone)]
pub struct CookieAccountCheck {
    pub index: usize,
    pub label: String,
    pub ok: bool,
    pub account_name: Option<String>,
    pub status: Option<u16>,
    pub reason: Option<String>,
}

impl FetchedPage {
    /// Parse `html` and reject login walls. Parser tests build pages from
    /// fixtures with this, bypassing the network.
    pub(crate) fn from_html(
        url: String,
        html: String,
        post_path: &str,
        partial: bool,
        deadline_cut: bool,
    ) -> FacebedResult<Self> {
        let page = Self::parse(url, html, post_path, partial, deadline_cut);
        check_or_raise(&page, post_path)?;
        Ok(page)
    }

    pub fn parse(
        url: String,
        html: String,
        post_path: &str,
        partial: bool,
        deadline_cut: bool,
    ) -> Self {
        let parse_started = Instant::now();
        let document = Html::parse_document(&html);
        tracing::debug!(
            path = %post_path,
            partial,
            parse_ms = parse_started.elapsed().as_millis(),
            "facebook html parsed"
        );
        Self {
            url,
            html,
            document,
            partial,
            deadline_cut,
            json_blocks: OnceLock::new(),
        }
    }

    pub fn document(&self) -> &Html {
        &self.document
    }

    pub fn is_partial(&self) -> bool {
        self.partial
    }

    /// True when the body read was abandoned at the `cut_after` given to
    /// [`Fetcher::fetch_until`] without the scanner matching. The page is an
    /// incomplete prefix — not an early-stop on recognized data — so callers
    /// should treat parse failures on it as "no data yet", not "parser bug".
    pub fn was_cut_by_deadline(&self) -> bool {
        self.deadline_cut
    }

    /// The page's JSON blocks, largest first, each decoded when first needed.
    pub fn json_block_texts(&self) -> &[JsonBlockText] {
        self.json_blocks
            .get_or_init(|| get_json_block_texts(self.document(), true))
    }
}

/// Fallback UA when an account has no `user_agent` set in its cookie file
/// and for anonymous (no-cookie) requests.
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36";

const HEADERS: &[(&str, &str)] = &[
    ("accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/jxl,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7"),
    ("accept-language", "en-US,en;q=0.9"),
    ("cache-control", "no-cache"),
    ("pragma", "no-cache"),
    ("priority", "u=0, i"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-site", "none"),
];
const SHARE_HEAD_USER_AGENT: &str = "python-requests/2.32.3";
const PROFILE_LOOKUP_BUDGET: Duration = Duration::from_millis(500);
const PROFILE_CACHE_TTL: Duration = Duration::from_secs(3600);
const PROFILE_MISS_TTL: Duration = Duration::from_secs(90);
const PROFILE_CACHE_MAX: usize = 512;

/// A connection that died without a FIN or RST while pooled (NAT timeout, route
/// change) swallows every request sent on it. One idle for this long is pinged
/// together with the next request. Longer than any pause seen in a healthy
/// Facebook response (2.5s): a ping during one would delay hyper's adaptive
/// window, which shares the ping slot.
const PING_AFTER_SILENCE: Duration = Duration::from_secs(3);
/// Closing fails every request on the connection, so this outlasts a 2s stall
/// of the upstream, yet leaves enough of the response budget to resend.
const PING_TIMEOUT: Duration = Duration::from_millis(2500);
const VIDEO_HEAD_TIMEOUT: Duration = Duration::from_millis(750);

/// Cap the post parser passes to [`Fetcher::fetch_until`] for a page whose
/// scanner has not matched. Gated-group shells carry no post data, so the
/// scanner never fires and Facebook's throttled body read (observed as slow
/// as ~40 KB/s) would otherwise run past Discord's response budget and turn
/// a fast "no access" error into a timeout embed. Prod history (30d, 181
/// partial fetches): the scanner matched at p99 2.9s / max 3.4s, so 4.5s
/// never cuts a fetch that would have gone on to succeed.
pub(crate) const PARTIAL_STREAM_DEADLINE: Duration = Duration::from_millis(4500);

/// Stop reading a page here and parse what arrived. The largest real page seen
/// is 7.9 MB, and embed data sits in the first third of it.
pub const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;

/// Past this many page bytes in flight, hedged reads are dropped.
pub const HEDGE_PAGE_BUDGET: usize = 96 * 1024 * 1024;

const VIDEO_HEAD_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const VIDEO_HEAD_CACHE_MAX: usize = 256;

/// Lowest bitrate believed in [`max_size_from_url`]; the lowest seen on a real
/// video was 92 kbit/s, so less suggests that the unit changed.
const MIN_VIDEO_BITRATE: u64 = 50_000;
/// How far a video may exceed its estimate. The worst seen was 1.0045.
const VIDEO_ESTIMATE_SLACK: u64 = 2;

/// Largest size a video should have, from its own fbcdn URL: `bitrate` is the
/// file's average (audio included) and base64 `efg` holds `duration_s`, whole
/// seconds rounded down. `None` when a field is missing or implausible.
///
/// Of 19 real HEADs (2026-12-25, 1.4-107 MB, uploads 0-2250 days old), 18 were
/// at or below this and one was 0.45% above it (cause unknown).
fn max_size_from_url(url: &str) -> Option<u64> {
    let url = Url::parse(url).ok()?;
    if !url.host_str().is_some_and(is_facebook_media_host) {
        return None;
    }
    let param = |key: &str| url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v);
    let bitrate: u64 = param("bitrate")?.parse().ok()?;
    let efg: Value = serde_json::from_str(&b64_decode_ascii(&param("efg")?)?).ok()?;
    let seconds = efg.get("duration_s")?.as_u64()?;
    if bitrate < MIN_VIDEO_BITRATE || seconds == 0 {
        return None;
    }
    Some(bitrate.checked_mul(seconds.checked_add(1)?)? / 8)
}

impl Fetcher {
    pub fn new(cookies: Arc<arc_swap::ArcSwap<CookieJar>>) -> anyhow::Result<Self> {
        let client = Client::builder()
            .gzip(true)
            .brotli(true)
            .http2_adaptive_window(true)
            .http2_keep_alive_interval(Some(PING_AFTER_SILENCE))
            .http2_keep_alive_timeout(PING_TIMEOUT)
            .pool_idle_timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(5))
            // Generous on purpose: FB throttles some 3–6 MB pages to
            // ~0.25 MB/s; timing out mid-body turns a classifiable page
            // into an opaque decode error.
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 {
                    attempt.error("too many redirects")
                } else if leaves_share_link(attempt.previous(), attempt.url())
                    || leaves_profile_link(attempt.previous(), attempt.url())
                {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .build()?;
        Ok(Self {
            client,
            cookies,
            media_size_cache: Mutex::new(TtlMap::new(VIDEO_HEAD_CACHE_TTL, VIDEO_HEAD_CACHE_MAX)),
            distrust_estimates: AtomicBool::new(false),
            profile_cache: Mutex::new(TtlMap::new(PROFILE_CACHE_TTL, PROFILE_CACHE_MAX)),
            page_bytes_in_flight: Arc::default(),
        })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn cookies(&self) -> &Arc<arc_swap::ArcSwap<CookieJar>> {
        &self.cookies
    }

    pub async fn check_cookie_accounts(&self) -> Vec<CookieAccountCheck> {
        let n = self.cookies.load().len();
        let mut checks = Vec::with_capacity(n);
        for i in 0..n {
            checks.push(self.check_cookie_account(i).await);
        }
        checks
    }

    /// Load `/me` as one account. An account Facebook blocks is cooled down, so
    /// requests stop trying it first; a network error is no evidence of that.
    pub async fn check_cookie_account(&self, account_index: usize) -> CookieAccountCheck {
        let guard = self.cookies.load();
        let Some(acc) = guard.account_at(account_index) else {
            return CookieAccountCheck {
                index: account_index,
                label: format!("#{account_index}"),
                ok: false,
                account_name: None,
                status: None,
                reason: Some("account missing".into()),
            };
        };
        let label = acc.label.clone();
        let cookie = acc.header_value();
        let user_agent = acc
            .user_agent
            .clone()
            .unwrap_or_else(|| DEFAULT_USER_AGENT.to_owned());

        let mut req = self.client.get("https://www.facebook.com/me");
        for (k, v) in HEADERS {
            req = req.header(*k, *v);
        }
        req = req
            .header("cookie", cookie)
            .header("user-agent", user_agent);

        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(e) => {
                return CookieAccountCheck {
                    index: account_index,
                    label,
                    ok: false,
                    account_name: None,
                    status: e.status().map(|s| s.as_u16()),
                    reason: Some(format!("http: {e}")),
                };
            }
        };
        let status = resp.status();
        let final_url = resp.url().to_string();
        let body = match read_page(resp).await {
            Ok(body) => body,
            Err(e) => {
                return CookieAccountCheck {
                    index: account_index,
                    label,
                    ok: false,
                    account_name: None,
                    status: Some(status.as_u16()),
                    reason: Some(format!("read body: {e}")),
                };
            }
        };

        if !status.is_success() {
            return CookieAccountCheck {
                index: account_index,
                label,
                ok: false,
                account_name: None,
                status: Some(status.as_u16()),
                reason: Some(format!("status {status}")),
            };
        }

        let doc = Html::parse_document(&body);
        if let Some(reason) = cookie_probe_blocked_reason(&final_url, &body, &doc) {
            guard.mark_failed(account_index);
            return CookieAccountCheck {
                index: account_index,
                label,
                ok: false,
                account_name: None,
                status: Some(status.as_u16()),
                reason: Some(reason.into()),
            };
        }

        let account_name = extract_account_name(&doc, &body);
        let ok = account_name.is_some();
        CookieAccountCheck {
            index: account_index,
            label,
            ok,
            account_name,
            status: Some(status.as_u16()),
            reason: if ok {
                None
            } else {
                Some("account name not found".into())
            },
        }
    }

    /// Whether a video is over `limit` bytes; `None` when its size is unknown.
    /// Only a HEAD can say yes. When the URL's own estimate is under the limit
    /// even with [`VIDEO_ESTIMATE_SLACK`], the answer is no without waiting for
    /// the HEAD, which then checks the estimate in the background: one miss
    /// and every later video waits for its HEAD again, until a restart.
    pub async fn video_exceeds(self: &Arc<Self>, url: &str, limit: u64) -> Option<bool> {
        let most = max_size_from_url(url)
            .and_then(|size| size.checked_mul(VIDEO_ESTIMATE_SLACK))
            .filter(|most| *most <= limit && !self.distrust_estimates.load(Ordering::Relaxed));
        let Some(most) = most else {
            return Some(self.head_content_length(url).await? > limit);
        };
        let (fetcher, url) = (Arc::clone(self), url.to_owned());
        tokio::spawn(async move {
            if let Some(size) = fetcher
                .head_content_length(&url)
                .await
                .filter(|s| *s > most)
            {
                fetcher.distrust_estimates.store(true, Ordering::Relaxed);
                tracing::warn!(size, most, "video url estimate was wrong; no longer used");
            }
        });
        Some(false)
    }

    /// HEAD the URL and return `Content-Length` if the server advertises one.
    /// Used to gate Discord embed size — Discord's media proxy refuses to
    /// inline videos past ~25 MB, so we want to detect oversize before we
    /// hand the URL off as an `og:video`. Returns `None` on transport error,
    /// non-2xx response, or missing/unparseable header.
    async fn head_content_length(&self, url: &str) -> Option<u64> {
        let host_ok = Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(is_facebook_media_host))
            .unwrap_or(false);
        if !host_ok {
            return None;
        }
        let started = Instant::now();
        let now = Instant::now();
        if let Ok(mut cache) = self.media_size_cache.lock() {
            if let Some(value) = cache.get(url, now) {
                tracing::debug!(
                    size = ?value,
                    cached = true,
                    elapsed_ms = started.elapsed().as_millis(),
                    "video size probe done"
                );
                return value;
            }
        }

        let resp = match self
            .client
            .head(url)
            .timeout(VIDEO_HEAD_TIMEOUT)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                let e = e.without_url();
                tracing::debug!(
                    error = %e,
                    elapsed_ms = started.elapsed().as_millis(),
                    "video size probe failed"
                );
                if let Ok(mut cache) = self.media_size_cache.lock() {
                    cache.insert(url, None, Instant::now());
                }
                return None;
            }
        };
        let status = resp.status();
        if !resp.status().is_success() {
            if let Ok(mut cache) = self.media_size_cache.lock() {
                cache.insert(url, None, Instant::now());
            }
            tracing::debug!(
                status = %status,
                elapsed_ms = started.elapsed().as_millis(),
                "video size probe rejected status"
            );
            return None;
        }
        let value = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        if let Ok(mut cache) = self.media_size_cache.lock() {
            cache.insert(url, value, Instant::now());
        }
        tracing::debug!(
            status = %status,
            size = ?value,
            cached = false,
            elapsed_ms = started.elapsed().as_millis(),
            "video size probe done"
        );
        value
    }

    pub async fn resolve_profile_handle(&self, author_id: &str) -> Option<String> {
        if author_id.is_empty() || !author_id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return None;
        }
        if let Ok(mut cache) = self.profile_cache.lock() {
            if let Some(value) = cache.get(author_id, Instant::now()) {
                return value;
            }
        }
        let budget = RESPONSE_DEADLINE
            .try_with(|deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .saturating_sub(Duration::from_millis(100))
            })
            .unwrap_or(PROFILE_LOOKUP_BUDGET)
            .min(PROFILE_LOOKUP_BUDGET);
        if budget.is_zero() {
            return None;
        }
        let value = match tokio::time::timeout(budget, self.fetch_profile_handle(author_id)).await {
            Ok(value) => value,
            // If a caller-shortened deadline cut the lookup short, do not
            // cache a 90s miss that would suppress later lookups.
            Err(_elapsed) if budget < PROFILE_LOOKUP_BUDGET => return None,
            Err(_elapsed) => None,
        };
        // Guests can't see most profiles; a guest miss says nothing about
        // what a cookie account would get, so don't let it shadow them.
        if value.is_none() && is_guest() {
            return None;
        }
        if let Ok(mut cache) = self.profile_cache.lock() {
            let ttl = if value.is_some() {
                PROFILE_CACHE_TTL
            } else {
                PROFILE_MISS_TTL
            };
            cache.insert_for(author_id, value.clone(), Instant::now(), ttl);
        }
        value
    }

    async fn fetch_profile_handle(&self, author_id: &str) -> Option<String> {
        let mut profile_url = Url::parse("https://www.facebook.com/profile.php").ok()?;
        profile_url.query_pairs_mut().append_pair("id", author_id);
        // Reuse the successful scrape identity. This optional decoration must
        // never walk the entire cookie pool or prevent a usable embed.
        let account_index = if self.cookies.load().is_empty() {
            None
        } else {
            ACCOUNT_OVERRIDE.try_with(|index| *index).unwrap_or(Some(0))
        };
        let mut request = self.client.head(profile_url.as_str());
        for (key, value) in HEADERS {
            request = request.header(*key, *value);
        }
        let response = attach_share_identity(self, request, account_index, DEFAULT_USER_AGENT)
            .send()
            .await
            .ok()?;
        if let Some(target) = redirect_target(&response) {
            return profile_handle_from_url(&target);
        }
        response
            .status()
            .is_success()
            .then(|| profile_handle_from_url(response.url().as_str()))
            .flatten()
    }

    async fn send_facebook_get(
        &self,
        post_path: &str,
        started: Instant,
    ) -> FacebedResult<(String, reqwest::Response, String, u128)> {
        let url = facebook_fetch_url(post_path)?;
        let (req, account_label) = self.request_for(&url);
        let resp = req.send().await?;
        let response_ms = started.elapsed().as_millis();
        let status = resp.status();
        let final_url = resp.url().to_string();
        let retry_after = retry_after_secs(&resp);
        if let Some(err) = classify_block(status, &final_url, retry_after) {
            tracing::warn!(path = %post_path, account = %account_label, status = %status, final_url = %final_url, response_ms, "fetch blocked");
            return Err(err);
        }
        Ok((url, resp, account_label, response_ms))
    }

    /// Fetch a Facebook path. Optionally attach cookies. Raises LoginWall on login walls.
    pub async fn fetch(&self, post_path: &str) -> FacebedResult<FetchedPage> {
        let page = self.fetch_until(post_path, None, |_| false).await?;
        check_or_raise(&page, post_path)?;
        Ok(page)
    }

    /// Fetch a Facebook path, stopping early once `should_stop` says the
    /// downloaded prefix contains enough data for the caller. If it never
    /// matches, this behaves like [`fetch`], except that with `cut_after` the
    /// read is abandoned that long into the body (see
    /// [`FetchedPage::was_cut_by_deadline`]). Unlike [`fetch`] it does not
    /// reject login walls, so the caller must run [`check_or_raise`].
    pub async fn fetch_until<F>(
        &self,
        post_path: &str,
        cut_after: Option<Duration>,
        mut should_stop: F,
    ) -> FacebedResult<FetchedPage>
    where
        F: FnMut(&[u8]) -> bool,
    {
        let (url, body, early, deadline_cut) = self
            .stream_until(post_path, cut_after, |bytes| {
                should_stop(bytes).then_some(())
            })
            .await?;
        Ok(FetchedPage::parse(
            url,
            body.into_html(),
            post_path,
            early.is_some() || deadline_cut,
            deadline_cut,
        ))
    }

    /// Streaming fetch that lets the stop hook parse and return a completed
    /// result directly (`EarlyFetch::Early(T)`), avoiding a second `from_html`
    /// DOM parse on the prefix when stopping early. If the hook never returns
    /// `Some`, reads to EOF and returns `EarlyFetch::Full(FetchedPage)`.
    pub async fn fetch_until_with<T, F>(
        &self,
        post_path: &str,
        cut_after: Option<Duration>,
        try_stop: F,
    ) -> FacebedResult<EarlyFetch<T>>
    where
        F: FnMut(&[u8]) -> Option<T>,
    {
        let (url, body, early, deadline_cut) =
            self.stream_until(post_path, cut_after, try_stop).await?;
        if let Some(done) = early {
            return Ok(EarlyFetch::Early(done));
        }
        let html = body.into_html();
        let page = FetchedPage::from_html(url, html, post_path, deadline_cut, deadline_cut)?;
        Ok(EarlyFetch::Full(page))
    }

    async fn stream_until<T, F>(
        &self,
        post_path: &str,
        cut_after: Option<Duration>,
        mut try_stop: F,
    ) -> FacebedResult<(String, PageBody, Option<T>, bool)>
    where
        F: FnMut(&[u8]) -> Option<T>,
    {
        let started = Instant::now();
        let (url, mut resp, account_label, response_ms) =
            self.send_facebook_get(post_path, started).await?;
        let status = resp.status();
        let final_url = resp.url().to_string();
        let mut body = PageBody {
            in_flight: self.page_bytes_in_flight.clone(),
            bytes: Vec::new(),
        };
        let mut early: Option<T> = None;
        let mut deadline_cut = false;
        let read_started = Instant::now();
        loop {
            let next = match cut_after {
                Some(cut_after) => {
                    let remaining = cut_after.saturating_sub(read_started.elapsed());
                    if remaining.is_zero() {
                        deadline_cut = true;
                        break;
                    }
                    match tokio::time::timeout(remaining, body.read_chunk(&mut resp)).await {
                        Ok(next) => next,
                        Err(_elapsed) => {
                            deadline_cut = true;
                            break;
                        }
                    }
                }
                None => body.read_chunk(&mut resp).await,
            };
            if !next? {
                break;
            }
            if let Some(done) = try_stop(&body.bytes) {
                early = Some(done);
                break;
            }
        }
        let read_ms = read_started.elapsed().as_millis();
        if deadline_cut {
            tracing::warn!(
                path = %post_path,
                account = %account_label,
                len = body.bytes.len(),
                read_ms,
                "partial stream deadline exceeded (cut)"
            );
        }
        tracing::debug!(
            path = %post_path,
            account = %account_label,
            status = %status,
            final_url = %final_url,
            len = body.bytes.len(),
            partial = early.is_some() || deadline_cut,
            response_ms,
            read_ms,
            total_ms = started.elapsed().as_millis(),
            "fetch done"
        );
        Ok((url, body, early, deadline_cut))
    }

    /// Returns once page reads hold more than [`HEDGE_PAGE_BUDGET`].
    pub async fn page_budget_exceeded(&self) {
        while self.page_bytes_in_flight.load(Ordering::Relaxed) <= HEDGE_PAGE_BUDGET {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// GET `url` as the attempt's identity: the account in [`ACCOUNT_OVERRIDE`]
    /// (account 0 outside a race), or no cookies for guest (`None`).
    fn request_for(&self, url: &str) -> (RequestBuilder, String) {
        let mut req = self.client.get(url);
        for (k, v) in HEADERS {
            req = req.header(*k, *v);
        }
        let mut account_label = String::new();
        let mut user_agent: &str = DEFAULT_USER_AGENT;
        let guard = self.cookies.load();
        let index = ACCOUNT_OVERRIDE.try_with(|i| *i).unwrap_or(Some(0));
        if let Some(acc) = index.and_then(|i| guard.account_at(i)) {
            account_label = acc.label.clone();
            req = req.header("cookie", acc.header_value());
            if let Some(ua) = acc.user_agent.as_deref() {
                user_agent = ua;
            }
        }
        (req.header("user-agent", user_agent), account_label)
    }
}

/// A page being read, counted in `in_flight` until it is parsed or dropped.
#[derive(Default)]
struct PageBody {
    bytes: Vec<u8>,
    in_flight: Arc<AtomicUsize>,
}

impl PageBody {
    /// Append the next chunk; false at the end of the page or at [`MAX_PAGE_BYTES`].
    async fn read_chunk(&mut self, resp: &mut reqwest::Response) -> FacebedResult<bool> {
        let room = MAX_PAGE_BYTES - self.bytes.len();
        if room == 0 {
            tracing::warn!(url = %resp.url(), "page cut at the size limit");
            return Ok(false);
        }
        let Some(chunk) = resp.chunk().await? else {
            return Ok(false);
        };
        let chunk = &chunk[..chunk.len().min(room)];
        self.bytes.extend_from_slice(chunk);
        self.in_flight.fetch_add(chunk.len(), Ordering::Relaxed);
        Ok(true)
    }

    /// Reuses the buffer unless a read cut mid-character needs repair.
    fn into_html(mut self) -> String {
        let bytes = std::mem::take(&mut self.bytes);
        self.in_flight.fetch_sub(bytes.len(), Ordering::Relaxed);
        String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
    }
}

impl Drop for PageBody {
    fn drop(&mut self) {
        self.in_flight
            .fetch_sub(self.bytes.len(), Ordering::Relaxed);
    }
}

async fn read_page(mut resp: reqwest::Response) -> FacebedResult<String> {
    let mut body = PageBody::default();
    while body.read_chunk(&mut resp).await? {}
    Ok(body.into_html())
}

/// Resolve `post_path` to an absolute URL, refusing anything that is not a
/// Facebook page host. Content fetches can attach the account cookie, so only
/// Facebook page hosts may receive these requests.
fn facebook_fetch_url(post_path: &str) -> FacebedResult<String> {
    let url = ensure_absolute(post_path);
    let allowed = Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(is_facebook_page_host))
        .unwrap_or(false);
    if allowed {
        Ok(url)
    } else {
        Err(FacebedError::no_data(format!(
            "refusing to fetch non-Facebook host for {post_path}"
        )))
    }
}

/// Latest a guest share lookup may finish. Leaves the scrape that follows 3.5s
/// of the 8.5s response budget.
const SHARE_GUEST_DEADLINE: Duration = Duration::from_secs(5);

/// Resolve a `/share/v/...` or `/share/[pr]/...` link to its canonical
/// content path.
///
/// Cookie accounts are tried in configured priority order, then guest once if
/// that still leaves time to scrape the post. `on_blocked` hears about each
/// account Facebook sent to a login or checkpoint page instead.
pub async fn resolve_share_link(
    fetcher: &Fetcher,
    path: &str,
    mut on_blocked: impl FnMut(usize, &FacebedError),
) -> FacebedResult<Option<String>> {
    let started = Instant::now();
    let order = fetcher.cookies.load().priority_order();
    if order.is_empty() {
        return resolve_share_link_as(fetcher, path, None).await;
    }

    let mut group_landing = false;
    for account_index in order {
        let label = share_account_label(fetcher, Some(account_index));
        match resolve_share_link_as(fetcher, path, Some(account_index)).await {
            Ok(Some(resolved)) if share_resolution_usable(&resolved) => {
                tracing::debug!(account = %label, resolved = %resolved, "resolved share link with account");
                return Ok(Some(resolved));
            }
            Ok(resolved) => {
                group_landing |= resolved.is_some();
                tracing::warn!(
                    account = %label,
                    resolved = %resolved.as_deref().unwrap_or(""),
                    "account share resolve did not produce post target"
                );
            }
            Err(e) => {
                tracing::warn!(account = %label, error = %e, "account share resolve failed");
                if matches!(e, FacebedError::LoginWall(_) | FacebedError::Checkpointed) {
                    on_blocked(account_index, &e);
                }
            }
        }
    }

    // Guests hit a login wall on group posts, so asking would only delay the
    // answer that nobody can see this one.
    if group_landing {
        return Ok(None);
    }
    let budget = SHARE_GUEST_DEADLINE.saturating_sub(started.elapsed());
    let guest = tokio::time::timeout(budget, resolve_share_link_as(fetcher, path, None)).await;
    let resolved = guest.ok().and_then(Result::ok).flatten();
    Ok(resolved.filter(|resolved| share_resolution_usable(resolved)))
}

#[cfg(test)]
impl Fetcher {
    /// A fetcher whose `www.facebook.com` is a local server at `addr`. Redirects
    /// are not followed, like the hop out of a share link in production.
    pub fn with_fake_facebook(jar: CookieJar, addr: std::net::SocketAddr) -> Self {
        let mut fetcher = Self::new(Arc::new(arc_swap::ArcSwap::from_pointee(jar))).unwrap();
        fetcher.client = Client::builder()
            .resolve("www.facebook.com", addr)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        fetcher
    }
}

/// Resolve a share link as one account, or as guest for `None`.
async fn resolve_share_link_as(
    fetcher: &Fetcher,
    path: &str,
    account_index: Option<usize>,
) -> FacebedResult<Option<String>> {
    let is_share_v = is_share_v_path(path);
    if let Some(resolved) = resolve_share_link_head(fetcher, path, account_index).await {
        reject_blocked_target(&resolved)?;
        if head_target_usable(&resolved, is_share_v) {
            return Ok(Some(resolved));
        }
    }
    let resolved = resolve_share_link_body(fetcher, path, account_index, is_share_v).await?;
    if let Some(resolved) = resolved.as_deref() {
        reject_blocked_target(resolved)?;
    }
    Ok(resolved)
}

/// A share link "resolved" to a login, checkpoint or recovery page: Facebook
/// blocked whoever asked, and the address says nothing about the post.
fn reject_blocked_target(path: &str) -> FacebedResult<()> {
    match path.split(['/', '?']).next() {
        Some("login" | "login.php") => Err(FacebedError::LoginWall(
            "share link redirected to login".into(),
        )),
        Some("checkpoint" | "recover") => Err(FacebedError::checkpointed()),
        _ => Ok(()),
    }
}

fn is_share_v_path(path: &str) -> bool {
    path.trim_start_matches('/').starts_with("share/v/")
}

fn is_post_like_share_target(path: &str) -> bool {
    let parsed = Url::parse(&ensure_absolute(path)).ok();
    let path = parsed
        .as_ref()
        .map(|u| u.path().trim_start_matches('/'))
        .unwrap_or_else(|| path.trim_start_matches('/'));
    path.starts_with("watch")
        || path.starts_with("reel/")
        || path.contains("/videos/")
        || (path.starts_with("groups/")
            && (path.contains("/permalink/") || path.contains("/posts/")))
}

fn head_target_usable(path: &str, is_share_v: bool) -> bool {
    !is_group_landing_target(path) && (!is_share_v || is_post_like_share_target(path))
}

fn share_resolution_usable(resolved: &str) -> bool {
    !resolved.is_empty() && !is_group_landing_target(resolved)
}

fn is_group_landing_target(path: &str) -> bool {
    let parsed = Url::parse(&ensure_absolute(path)).ok();
    if let Some(url) = parsed.as_ref() {
        if url
            .query_pairs()
            .any(|(k, v)| k == "multi_permalinks" && !v.is_empty())
        {
            return false;
        }
    }
    let path = parsed
        .as_ref()
        .map(|u| u.path().trim_matches('/'))
        .unwrap_or_else(|| path.trim_matches('/'));
    path.starts_with("groups/") && (path.ends_with("/about") || path.split('/').count() <= 2)
}

async fn resolve_share_link_body(
    fetcher: &Fetcher,
    path: &str,
    account_index: Option<usize>,
    is_share_v: bool,
) -> FacebedResult<Option<String>> {
    let started = Instant::now();
    let url = ensure_absolute(path);
    let build_get = |target: &str| {
        let mut req = fetcher.client().get(target);
        for (k, v) in HEADERS {
            req = req.header(*k, *v);
        }
        attach_share_identity(
            fetcher,
            req,
            account_index,
            "Mozilla/5.0 (compatible; Discordbot/2.0; +https://discordapp.com)",
        )
    };
    let mut resp = build_get(&url).send().await?;
    let mut status = resp.status();
    let mut stopped_redirect = redirect_target(&resp);
    // When HEAD fell back to body resolution because the stopped redirect
    // wasn't usable (e.g. a group landing or non-post /share/v/ target),
    // follow that validated Facebook target so we can read canonical/og:url
    // from `<head>`.
    if let Some(target) = stopped_redirect.as_deref() {
        let usable = facebook_path_from_url(target).is_some_and(|p| {
            head_target_usable(&p, is_share_v) || reject_blocked_target(&p).is_err()
        });
        let host_ok = Url::parse(target)
            .ok()
            .and_then(|u| u.host_str().map(is_facebook_page_host))
            .unwrap_or(false);
        if !usable && host_ok {
            resp = build_get(target).send().await?;
            status = resp.status();
            stopped_redirect = redirect_target(&resp);
        }
    }
    let response_ms = started.elapsed().as_millis();
    let final_url = stopped_redirect
        .clone()
        .unwrap_or_else(|| resp.url().to_string());
    let read_started = Instant::now();
    let body = if stopped_redirect.is_some() {
        String::new()
    } else {
        read_head_bytes(&mut resp).await?
    };
    let read_ms = read_started.elapsed().as_millis();

    // Prefer og:url / link[rel=canonical] from the response body — that
    // value is the page's own declared canonical path, not just wherever
    // the redirect chain happened to land.
    let canonical = (!body.is_empty())
        .then(|| extract_canonical_url(&body))
        .flatten();

    let resolved = match canonical {
        Some(u) => u,
        None => {
            let still_on_share = final_url == url
                || final_url.starts_with("https://www.facebook.com/share")
                || final_url.starts_with("http://www.facebook.com/share");
            if still_on_share {
                return Ok(None);
            }
            final_url.clone()
        }
    };

    let stripped = facebook_share_target(resp.url(), &resolved);
    tracing::debug!(
        path = %path,
        account = %share_account_label(fetcher, account_index),
        status = %status,
        final_url = %final_url,
        resolved = %stripped.as_deref().unwrap_or(""),
        len = body.len(),
        response_ms,
        read_ms,
        total_ms = started.elapsed().as_millis(),
        "share body resolve done"
    );
    Ok(stripped)
}

async fn resolve_share_link_head(
    fetcher: &Fetcher,
    path: &str,
    account_index: Option<usize>,
) -> Option<String> {
    let started = Instant::now();
    let url = ensure_absolute(path);
    let mut req = fetcher.client().head(&url);
    for (k, v) in HEADERS {
        req = req.header(*k, *v);
    }
    req = attach_share_identity(fetcher, req, account_index, SHARE_HEAD_USER_AGENT);
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::debug!(
                path = %path,
                account = %share_account_label(fetcher, account_index),
                error = %e,
                elapsed_ms = started.elapsed().as_millis(),
                "share head resolve failed"
            );
            return None;
        }
    };
    let status = resp.status();
    let final_url = redirect_target(&resp).unwrap_or_else(|| resp.url().to_string());
    if final_url == url {
        tracing::debug!(
            path = %path,
            account = %share_account_label(fetcher, account_index),
            status = %status,
            final_url = %final_url,
            resolved = ?Option::<String>::None,
            elapsed_ms = started.elapsed().as_millis(),
            "share head resolve done"
        );
        return None;
    }
    let resolved = facebook_path_from_url(&final_url);
    tracing::debug!(
        path = %path,
        account = %share_account_label(fetcher, account_index),
        status = %status,
        final_url = %final_url,
        resolved = ?resolved,
        elapsed_ms = started.elapsed().as_millis(),
        "share head resolve done"
    );
    resolved
}

/// Redirect policy test: the hop that leaves a `/share/` link for the post it
/// points at. Only applies to requests that originated at `/share/`. Resolution
/// only needs that `Location`; following it would make Facebook render the
/// whole post page (+90-300ms) just to be thrown away.
///
/// Exception: `/share/r/` and `/share/v/` frequently hop through `/story.php`
/// before redirecting to `/reel/<id>/` or `/watch`. Follow that intermediate
/// `/story.php` hop, then stop on the hop leaving `/story.php` so share
/// resolution lands on the real video/reel URL without rendering it.
fn leaves_share_link(previous: &[Url], to: &Url) -> bool {
    let is_share = |url: &Url| {
        url.host_str().is_some_and(is_facebook_page_host) && url.path().starts_with("/share/")
    };
    let is_share_video_or_reel = |url: &Url| {
        url.host_str().is_some_and(is_facebook_page_host)
            && (url.path().starts_with("/share/r/") || url.path().starts_with("/share/v/"))
    };
    let is_story_php = |url: &Url| {
        url.host_str().is_some_and(is_facebook_page_host)
            && url.path().trim_end_matches('/') == "/story.php"
    };
    let (Some(first), Some(from)) = (previous.first(), previous.last()) else {
        return false;
    };
    if !is_share(first) {
        return false;
    }
    if is_share(from) && !is_share(to) {
        return !(is_share_video_or_reel(from) && is_story_php(to));
    }
    is_story_php(from) && is_share_video_or_reel(first) && !is_story_php(to)
}

/// Redirect policy test: the hop that leaves `/profile.php` for the account's
/// vanity handle URL. Only applies to requests that originated at
/// `/profile.php` so `/me -> /profile.php -> /<vanity>` cookie health checks
/// and content redirects still follow through.
fn leaves_profile_link(previous: &[Url], to: &Url) -> bool {
    let is_profile = |url: &Url| {
        url.host_str().is_some_and(is_facebook_page_host)
            && url.path().trim_end_matches('/') == "/profile.php"
    };
    let (Some(first), Some(from)) = (previous.first(), previous.last()) else {
        return false;
    };
    is_profile(first) && is_profile(from) && !is_profile(to)
}

/// Read at most `SHARE_BODY_HEAD_CAP` bytes from a share-resolution response,
/// stopping as soon as `</head>` arrives. `extract_canonical_url` only inspects
/// `<link rel="canonical">` and `<meta property="og:url">` in `<head>`, so
/// draining the 2-5 MB body after `</head>` is pure waste.
const SHARE_BODY_HEAD_CAP: usize = 384 * 1024;

async fn read_head_bytes(resp: &mut reqwest::Response) -> FacebedResult<String> {
    let mut body = Vec::new();
    let mut scan_from = 0usize;
    while let Some(chunk) = resp.chunk().await? {
        body.extend_from_slice(&chunk);
        if find_head_end(&body[scan_from..]).is_some() || body.len() >= SHARE_BODY_HEAD_CAP {
            break;
        }
        scan_from = body.len().saturating_sub(6);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn find_head_end(bytes: &[u8]) -> Option<usize> {
    const NEEDLE: &[u8] = b"</head>";
    bytes
        .windows(NEEDLE.len())
        .position(|w| w.eq_ignore_ascii_case(NEEDLE))
}

/// Where a redirect stopped by [`leaves_share_link`] was headed.
fn redirect_target(resp: &reqwest::Response) -> Option<String> {
    if !resp.status().is_redirection() {
        return None;
    }
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)?
        .to_str()
        .ok()?;
    Some(resp.url().join(location).ok()?.to_string())
}

fn share_account_label(fetcher: &Fetcher, account_index: Option<usize>) -> String {
    let guard = fetcher.cookies.load();
    account_index
        .and_then(|i| guard.label_at(i))
        .unwrap_or("")
        .to_owned()
}

fn attach_share_identity(
    fetcher: &Fetcher,
    req: RequestBuilder,
    account_index: Option<usize>,
    fallback_ua: &'static str,
) -> RequestBuilder {
    let Some(account_index) = account_index else {
        return req.header("user-agent", fallback_ua);
    };
    let guard = fetcher.cookies.load();
    let Some(acc) = guard.account_at(account_index) else {
        return req.header("user-agent", fallback_ua);
    };
    let ua = acc.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT);
    req.header("cookie", acc.header_value())
        .header("user-agent", ua)
}

fn facebook_share_target(base: &Url, resolved: &str) -> Option<String> {
    let joined = base.join(resolved).ok()?;
    facebook_path_from_url(joined.as_str())
}

fn facebook_path_from_url(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw).ok()?;
    let host = parsed.host_str()?;
    if !matches!(host, "www.facebook.com" | "facebook.com" | "m.facebook.com") {
        return None;
    }
    let path = parsed.path().trim_start_matches('/');
    if path.is_empty() || path.starts_with("share/") {
        return None;
    }

    let mut out = path.to_owned();
    if let Some(q) = parsed.query().filter(|q| !q.is_empty()) {
        out.push('?');
        out.push_str(q);
    }
    Some(out)
}

pub(crate) fn is_named_handle(handle: &str) -> bool {
    !handle.is_empty()
        && !handle.eq_ignore_ascii_case("facebook.com")
        && !handle.eq_ignore_ascii_case("www.facebook.com")
        && !handle.to_ascii_lowercase().ends_with(".facebook.com")
        && handle
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_'))
        && handle.bytes().any(|byte| byte.is_ascii_alphabetic())
}

pub(crate) fn profile_handle_from_url(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw).ok()?;
    if !parsed.host_str().is_some_and(is_facebook_page_host) {
        return None;
    }
    let mut segments = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty());
    let handle = segments.next()?;
    let lower = handle.to_ascii_lowercase();
    if segments.next().is_some()
        || lower.ends_with(".php")
        || matches!(
            lower.as_str(),
            "checkpoint"
                | "groups"
                | "help"
                | "login"
                | "me"
                | "recover"
                | "reel"
                | "settings"
                | "share"
                | "watch"
        )
    {
        return None;
    }
    is_named_handle(handle).then(|| handle.to_owned())
}

/// Pull the post's canonical URL out of an FB share-page HTML body. Tries
/// `<link rel="canonical">` first, falls back to `<meta property="og:url">`.
/// Skips values that point back at /share/ to avoid loops.
fn extract_canonical_url(body: &str) -> Option<String> {
    let doc = Html::parse_document(body);
    if let Some(el) = doc.select(&CANONICAL_LINK_SEL).next() {
        if let Some(href) = el.value().attr("href") {
            if !href.contains("/share/") {
                return Some(href.to_owned());
            }
        }
    }
    for el in doc.select(&OG_URL_SEL) {
        if let Some(content) = el.value().attr("content") {
            if !content.contains("/share/") {
                return Some(content.to_owned());
            }
        }
    }
    None
}

fn extract_account_name(doc: &Html, body: &str) -> Option<String> {
    doc.select(&OG_TITLE_SEL)
        .next()
        .and_then(|el| el.value().attr("content"))
        .and_then(normalize_account_name)
        .or_else(|| page_title(doc).and_then(|s| normalize_account_name(&s)))
        .or_else(|| current_user_name_from_json_blocks(doc))
        .or_else(|| current_user_name_from_body(body))
}

fn page_title(doc: &Html) -> Option<String> {
    doc.select(&TITLE_SEL)
        .next()
        .map(|el| el.text().collect::<String>())
}

fn normalize_account_name(raw: &str) -> Option<String> {
    let decoded = html_escape::decode_html_entities(raw).to_string();
    let collapsed = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s = collapsed.trim();
    for suffix in [" | Facebook", " - Facebook"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim();
        }
    }
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let bad = [
        "facebook",
        "log in",
        "login",
        "sign up",
        "checkpoint",
        "unsupported browser",
        "privacy",
        "error",
        "not found",
    ];
    if bad.iter().any(|needle| lower.contains(needle)) {
        return None;
    }
    Some(s.to_owned())
}

fn cookie_probe_blocked_reason(final_url: &str, body: &str, doc: &Html) -> Option<&'static str> {
    let url = final_url.to_ascii_lowercase();
    if url.contains("/login") {
        return Some("login redirect");
    }
    if url.contains("/checkpoint") {
        return Some("checkpoint redirect");
    }
    if url.contains("/recover") {
        return Some("account recovery redirect");
    }
    if body.contains("login_data") || body.contains("useCometLogInFormQuery") {
        return Some("login wall");
    }
    if let Some(title) = page_title(doc) {
        let lower = title.to_ascii_lowercase();
        if lower.contains("log in") || lower.contains("checkpoint") {
            return Some("login title");
        }
    }
    None
}

fn current_user_name_from_json_blocks(doc: &Html) -> Option<String> {
    for block in get_json_blocks(doc, false) {
        let mut objects = Vec::new();
        jq::enumerate(&block, &mut objects);
        for obj in objects {
            let looks_like_current_user =
                obj.get("ACCOUNT_ID").is_some() || obj.get("USER_ID").is_some();
            if !looks_like_current_user {
                continue;
            }
            for key in ["NAME", "SHORT_NAME", "name"] {
                if let Some(name) = obj
                    .get(key)
                    .and_then(|v| v.as_str())
                    .and_then(normalize_account_name)
                {
                    return Some(name);
                }
            }
        }
    }
    None
}

static CURRENT_USER_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""NAME"\s*:\s*"((?:\\.|[^"\\])*)""#).unwrap());

fn current_user_name_from_body(body: &str) -> Option<String> {
    let mut offset = 0;
    while let Some(pos) = body[offset..].find("CurrentUserInitialData") {
        let start = offset + pos;
        if let Some(name) = name_in_body_window(body, start) {
            return Some(name);
        }
        offset = start + "CurrentUserInitialData".len();
    }
    None
}

fn name_in_body_window(body: &str, start: usize) -> Option<String> {
    let mut end = (start + 6000).min(body.len());
    while end > start && !body.is_char_boundary(end) {
        end -= 1;
    }
    let window = &body[start..end];
    let raw = CURRENT_USER_NAME_RE.captures(window)?.get(1)?.as_str();
    let decoded = serde_json::from_str::<String>(&format!("\"{raw}\"")).ok()?;
    normalize_account_name(&decoded)
}

static LOGIN_HREF_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/login\b").unwrap());
static LOGIN_META_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)URL\s*=\s*/login[/?]").unwrap());
pub(crate) static CANONICAL_LINK_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"link[rel="canonical"]"#).unwrap());
static REFRESH_META_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"meta[http-equiv="refresh"]"#).unwrap());
static JSON_SCRIPT_SEL: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(r#"script[type="application/json"][data-content-len][data-sjs]"#).unwrap()
});
pub(crate) static OG_URL_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"meta[property="og:url"]"#).unwrap());
pub static OG_TITLE_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"meta[property="og:title"]"#).unwrap());
static TITLE_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("title").unwrap());

/// Classify a Facebook response that indicates the request was blocked rather
/// than served. Rate limits are transient; checkpoint/recovery redirects need a
/// human to re-export cookies. Login walls are detected later by `check_or_raise`.
fn classify_block(
    status: reqwest::StatusCode,
    final_url: &str,
    retry_after: Option<u64>,
) -> Option<FacebedError> {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
    {
        return Some(FacebedError::rate_limited(retry_after));
    }
    let lower = final_url.to_ascii_lowercase();
    if lower.contains("/checkpoint") || lower.contains("/recover") {
        return Some(FacebedError::checkpointed());
    }
    None
}

/// Parse a `Retry-After` header expressed in whole seconds. HTTP-date form is
/// ignored; caller falls back to a default cooldown.
fn retry_after_secs(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// True when Facebook served a login wall instead of the content. A page
/// that carries post data wins over a stray login preloader.
pub fn is_login_wall(html: &Html, body: &str) -> bool {
    let attr_matches = |sel: &Selector, attr: &str, re: &Regex| {
        html.select(sel)
            .next()
            .and_then(|el| el.value().attr(attr))
            .is_some_and(|value| re.is_match(value))
    };
    attr_matches(&CANONICAL_LINK_SEL, "href", &LOGIN_HREF_RE)
        || attr_matches(&REFRESH_META_SEL, "content", &LOGIN_META_RE)
        || (!body.contains("i18n_reaction_count")
            && (body.contains("login_data") || body.contains("useCometLogInFormQuery")))
}

/// Facebook sends guests the whole reel next to the login preloader. A dead
/// cookie can get the same page and must stay a login wall, or its account is
/// never cooled down or reported.
fn is_guest_reel(page: &FetchedPage, post_path: &str) -> bool {
    is_guest()
        && reels::reel_id_from_path(post_path).is_some_and(|video_id| {
            page.json_block_texts()
                .iter()
                .filter(|block| block.text.contains("playback_video"))
                .any(|block| reels::guest_story(block, video_id).is_some())
        })
}

pub fn check_or_raise(page: &FetchedPage, post_path: &str) -> FacebedResult<()> {
    if is_login_wall(page.document(), &page.html) && !is_guest_reel(page, post_path) {
        return Err(FacebedError::LoginWall(format!(
            "Facebook served a login wall for {post_path} - content requires authentication"
        )));
    }
    Ok(())
}

/// A `\uXXXX` escape that decodes to an ASCII letter, digit or underscore.
static ESCAPED_WORD_CHAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\u00(?:3[0-9]|[46][1-9a-fA-F]|[57][0-9aA]|5[fF])").unwrap());

#[derive(Default)]
pub struct JsonBlockText {
    pub text: String,
    parsed: OnceLock<Option<Value>>,
    escaped_word: OnceLock<bool>,
}

impl JsonBlockText {
    pub fn new(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }

    pub fn json(&self) -> Option<&Value> {
        self.parsed
            .get_or_init(|| serde_json::from_str(&self.text).ok())
            .as_ref()
    }

    fn into_json(self) -> Option<Value> {
        self.parsed
            .into_inner()
            .unwrap_or_else(|| serde_json::from_str(&self.text).ok())
    }
}

/// Decoding every block is most of a page's CPU time, so a search for a key or
/// id skips blocks whose text rules it out. Reading a block any other way
/// decodes it.
impl jq::Tree for JsonBlockText {
    fn value(&self) -> &Value {
        self.json().unwrap_or(&Value::Null)
    }

    fn holding(&self, word: &str) -> Option<&Value> {
        // A word JSON escapes could hide is never ruled out.
        let escapable = |byte: u8| !byte.is_ascii_alphanumeric() && byte != b'_';
        if self.text.contains(word)
            || word.bytes().any(escapable)
            || *self
                .escaped_word
                .get_or_init(|| ESCAPED_WORD_CHAR_RE.is_match(&self.text))
        {
            return self.json();
        }
        #[cfg(test)]
        assert!(
            !serde_json::from_str::<Value>(&self.text).is_ok_and(|v| v.to_string().contains(word)),
            "skipped a block holding {word}"
        );
        None
    }
}

/// Extract every `<script type=application/json data-content-len=X data-sjs>` JSON blob.
/// Sorted by `data-content-len` desc when `sort=true` (Python behavior).
pub fn get_json_block_texts(html: &Html, sort: bool) -> Vec<JsonBlockText> {
    let mut entries: Vec<(i64, String)> = html
        .select(&JSON_SCRIPT_SEL)
        .filter_map(|el| {
            let len: i64 = el.value().attr("data-content-len")?.parse().ok()?;
            Some((len, el.text().collect::<String>()))
        })
        .collect();

    if sort {
        entries.sort_by_key(|a| std::cmp::Reverse(a.0));
    }

    entries
        .into_iter()
        .map(|(_, text)| JsonBlockText::new(text))
        .collect()
}

pub fn get_json_blocks(html: &Html, sort: bool) -> Vec<Value> {
    get_json_block_texts(html, sort)
        .into_iter()
        .filter_map(JsonBlockText::into_json)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        cookie_probe_blocked_reason, extract_account_name, facebook_path_from_url,
        facebook_share_target, find_head_end, head_target_usable, is_group_landing_target,
        is_login_wall, is_named_handle, is_post_like_share_target, leaves_profile_link,
        leaves_share_link, max_size_from_url, profile_handle_from_url, share_resolution_usable,
        Fetcher, JsonBlockText,
    };
    use crate::cookies::CookieJar;
    use crate::jq::{self, Tree};
    use crate::parsers::util::contains_id;
    use scraper::Html;
    use std::sync::Arc;
    use std::time::Instant;

    const VIDEO_LIMIT: u64 = 25 * 1024 * 1024;
    /// base64 of `{"vencode_tag":"x","duration_s":144}`, then with 0, then without.
    const EFG_144: &str = "eyJ2ZW5jb2RlX3RhZyI6IngiLCJkdXJhdGlvbl9zIjoxNDR9";
    const EFG_0: &str = "eyJ2ZW5jb2RlX3RhZyI6IngiLCJkdXJhdGlvbl9zIjowfQ==";
    const EFG_NO_DURATION: &str = "eyJ2ZW5jb2RlX3RhZyI6IngifQ==";

    fn video_url(host: &str, bitrate: &str, efg: &str) -> String {
        format!("https://{host}/v/a.mp4?_nc_cat=1&bitrate={bitrate}&efg={efg}&oh=0")
    }

    #[test]
    fn max_size_from_url_needs_every_field_to_be_plausible() {
        let host = "video.xx.fbcdn.net";
        // Real values: the HEAD said 6,039,596.
        let real = video_url(host, "334937", EFG_144);
        assert_eq!(max_size_from_url(&real), Some(6_070_733));
        for url in [
            format!("https://{host}/v/a.mp4"),
            format!("https://{host}/v/a.mp4?bitrate=334937"),
            format!("https://{host}/v/a.mp4?efg={EFG_144}"),
            video_url(host, "fast", EFG_144),
            video_url(host, "334", EFG_144),
            video_url(host, "18446744073709551615", EFG_144),
            video_url(host, "334937", "not!base64"),
            video_url(host, "334937", EFG_0),
            video_url(host, "334937", EFG_NO_DURATION),
            video_url("example.com", "334937", EFG_144),
        ] {
            assert_eq!(max_size_from_url(&url), None, "{url}");
        }
    }

    /// Sizes are planted in the HEAD cache, so nothing touches the network.
    #[tokio::test]
    async fn video_estimate_is_used_only_far_below_the_limit_and_until_it_is_wrong() {
        let cookies = Arc::new(arc_swap::ArcSwap::from_pointee(CookieJar::empty()));
        let fetcher = Arc::new(Fetcher::new(cookies).unwrap());
        let video = |bitrate: &str, real_size: u64| {
            let url = video_url("video.xx.fbcdn.net", bitrate, EFG_144);
            let mut cache = fetcher.media_size_cache.lock().unwrap();
            cache.insert(&url, Some(real_size), Instant::now());
            url
        };
        let oversized = VIDEO_LIMIT + 1;

        // Over half the limit, or far over it: the HEAD decides either way.
        let near = video("800000", oversized);
        assert_eq!(fetcher.video_exceeds(&near, VIDEO_LIMIT).await, Some(true));
        let looks_huge = video("9000000", 1_000);
        assert_eq!(
            fetcher.video_exceeds(&looks_huge, VIDEO_LIMIT).await,
            Some(false)
        );

        // Far under: answered from the URL, and an honest one stays trusted.
        let honest = video("334937", 6_039_596);
        assert_eq!(
            fetcher.video_exceeds(&honest, VIDEO_LIMIT).await,
            Some(false)
        );
        tokio::task::yield_now().await;
        let liar = video("334938", oversized);
        assert_eq!(fetcher.video_exceeds(&liar, VIDEO_LIMIT).await, Some(false));
        // The background HEAD caught it, so the next answer waits for a HEAD.
        tokio::task::yield_now().await;
        assert_eq!(fetcher.video_exceeds(&liar, VIDEO_LIMIT).await, Some(true));
    }

    #[test]
    fn json_block_searches_see_through_escapes_and_number_ids() {
        for text in [
            r#"{"id":"123","owner":{"name":"A"}}"#,
            r#"{"id":123,"owner":{"name":"A"}}"#,
            r#"{"id":"\u00312\u0033","\u006fwn\u0065r":{"name":"A"}}"#,
        ] {
            let block = JsonBlockText::new(text.into());
            assert!(jq::has(&block, &["owner"]), "{text}");
            assert_eq!(jq::all(&block, "name").len(), 1, "{text}");
            assert!(contains_id(&block, "123"), "{text}");
        }
        let block = JsonBlockText::new(r#"{"id":"a\/b\u003d"}"#.into());
        assert!(contains_id(&block, "a/b="));
    }

    #[test]
    fn json_block_is_decoded_only_when_it_may_match() {
        let block = JsonBlockText::new(r#"{"text":"Ti\u1ebfng \u00e1","n":1}"#.into());
        assert_eq!(jq::first(&block, "owner"), None);
        assert!(!contains_id(&block, "123"));
        assert!(block.parsed.get().is_none());
        assert_eq!(block.value()["n"], 1);

        let broken = JsonBlockText::new(r#"{"owner":"#.into());
        assert!(jq::first(&broken, "owner").is_none());
        assert!(broken.value().is_null());
    }

    #[test]
    fn facebook_path_from_url_keeps_query_for_real_targets() {
        assert_eq!(
            facebook_path_from_url("https://www.facebook.com/watch/?v=123&rdid=x"),
            Some("watch/?v=123&rdid=x".into())
        );
    }

    #[test]
    fn named_handle_rejects_facebook_domain_decorations() {
        assert!(is_named_handle("randomstringid"));
        assert!(!is_named_handle("1321620837694852"));
        assert!(!is_named_handle("www.facebook.com"));
        assert!(!is_named_handle("facebook.com"));
    }

    #[test]
    fn profile_handle_uses_redirected_facebook_vanity_path() {
        // Given
        let profile_url = "https://www.facebook.com/nguyen.jerry.3532/";

        // When
        let handle = profile_handle_from_url(profile_url);

        // Then
        assert_eq!(handle.as_deref(), Some("nguyen.jerry.3532"));
        assert_eq!(
            profile_handle_from_url("https://www.facebook.com/profile.php?id=123"),
            None
        );
        assert_eq!(
            profile_handle_from_url("https://www.facebook.com/login/"),
            None
        );
        assert_eq!(
            profile_handle_from_url("https://www.facebook.com/login.php?next=x"),
            None
        );
        assert_eq!(
            profile_handle_from_url("https://www.facebook.com/checkpoint.php"),
            None
        );
        assert_eq!(profile_handle_from_url("https://example.com/alice"), None);
    }

    #[tokio::test]
    async fn a_page_past_the_size_limit_is_cut_not_refused() {
        use axum::http::Response;

        let mut body = super::PageBody::default();
        // The limit falls inside the last character.
        let page = "x".repeat(super::MAX_PAGE_BYTES - 1) + "é";
        let mut resp = Response::new(page).into();
        assert!(body.read_chunk(&mut resp).await.unwrap());
        assert!(!body.read_chunk(&mut resp).await.unwrap());
        let html = body.into_html();
        assert!(html.ends_with("x\u{fffd}"));

        let err = crate::error::FacebedError::parse_with("no post", html, String::new());
        assert!(matches!(
            &err,
            crate::error::FacebedError::Parse { html: None, .. }
        ));
        assert_eq!(
            err.to_string(),
            "parse: no post (page cut at the size limit)"
        );
    }

    #[tokio::test]
    async fn fetch_rejects_a_login_wall() {
        use crate::error::FacebedError;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let wall = axum::response::Html(r#"<script>{"login_data":{}}</script>"#);
        let server = axum::Router::new().fallback(move || async move { wall });
        tokio::spawn(async move { axum::serve(listener, server).await });

        let fetcher = super::Fetcher::with_fake_facebook(super::CookieJar::empty(), addr);
        let page = format!("http://www.facebook.com:{}/photo/?fbid=1", addr.port());
        assert!(matches!(
            fetcher.fetch(&page).await,
            Err(FacebedError::LoginWall(_))
        ));
    }

    #[test]
    fn fetch_url_guard_allows_facebook_refuses_other_hosts() {
        use crate::error::FacebedError;

        assert_eq!(
            super::facebook_fetch_url("groups/1/posts/2").unwrap(),
            "https://www.facebook.com/groups/1/posts/2"
        );
        assert!(super::facebook_fetch_url("https://m.facebook.com/x").is_ok());
        assert!(matches!(
            super::facebook_fetch_url("https://example.com/x?type=3"),
            Err(FacebedError::NoData(_))
        ));
    }

    #[test]
    fn classify_block_flags_rate_limit_and_checkpoint() {
        use crate::error::FacebedError;
        use reqwest::StatusCode;

        assert!(matches!(
            super::classify_block(
                StatusCode::TOO_MANY_REQUESTS,
                "https://www.facebook.com/x",
                Some(30)
            ),
            Some(FacebedError::RateLimited {
                retry_after: Some(30)
            })
        ));
        assert!(matches!(
            super::classify_block(
                StatusCode::SERVICE_UNAVAILABLE,
                "https://www.facebook.com/x",
                None
            ),
            Some(FacebedError::RateLimited { retry_after: None })
        ));
        assert!(matches!(
            super::classify_block(
                StatusCode::OK,
                "https://www.facebook.com/checkpoint/?next=y",
                None
            ),
            Some(FacebedError::Checkpointed)
        ));
        assert!(super::classify_block(
            StatusCode::OK,
            "https://www.facebook.com/groups/1/posts/2",
            None
        )
        .is_none());
    }

    #[test]
    fn redirects_stop_only_where_a_share_link_exits() {
        let url = |s: &str| url::Url::parse(s).unwrap();
        let share = url("https://www.facebook.com/share/p/1G39pVFcK8/");
        let share_r = url("https://www.facebook.com/share/r/1EJ4fNGZCV/");
        let share_v = url("https://www.facebook.com/share/v/1TsArKrf6U/");
        let story = url("https://www.facebook.com/story.php?story_fbid=123&id=456");
        let reel = url("https://www.facebook.com/reel/982621564605492/");
        let post = url("https://www.facebook.com/groups/1/permalink/2/?rdid=x");

        assert!(leaves_share_link(std::slice::from_ref(&share), &post));
        assert!(!leaves_share_link(
            std::slice::from_ref(&share),
            &url("https://m.facebook.com/share/p/1G39pVFcK8/")
        ));
        assert!(!leaves_share_link(
            std::slice::from_ref(&post),
            &url("https://www.facebook.com/login/")
        ));
        assert!(!leaves_share_link(
            &[url("https://evil.example/share/p/x/")],
            &post
        ));
        assert!(!leaves_share_link(&[], &post));
        // /share/r/ and /share/v/ follow an intermediate /story.php hop, then
        // stop when /story.php redirects to the real reel/video URL.
        assert!(!leaves_share_link(std::slice::from_ref(&share_r), &story));
        assert!(!leaves_share_link(std::slice::from_ref(&share_v), &story));
        assert!(leaves_share_link(&[share_r, story.clone()], &reel));
        assert!(leaves_share_link(&[share_v, story], &reel));
    }

    #[test]
    fn redirects_stop_only_where_a_profile_link_exits() {
        let url = |s: &str| url::Url::parse(s).unwrap();
        let me = url("https://www.facebook.com/me");
        let profile = url("https://www.facebook.com/profile.php?id=100069776410903");
        let vanity = url("https://www.facebook.com/tintucvtv24/");

        assert!(leaves_profile_link(std::slice::from_ref(&profile), &vanity));
        assert!(!leaves_profile_link(
            std::slice::from_ref(&profile),
            &url("https://m.facebook.com/profile.php?id=100069776410903")
        ));
        // /me -> /profile.php -> /vanity (cookie health check) must keep following.
        assert!(!leaves_profile_link(&[me, profile.clone()], &vanity));
        assert!(!leaves_profile_link(
            std::slice::from_ref(&vanity),
            &url("https://www.facebook.com/login/")
        ));
        assert!(!leaves_profile_link(
            &[url("https://evil.example/profile.php?id=1")],
            &vanity
        ));
        assert!(!leaves_profile_link(&[], &vanity));
    }

    #[test]
    fn find_head_end_matches_case_insensitively() {
        assert_eq!(find_head_end(b"<html><head></head><body>"), Some(12));
        assert_eq!(find_head_end(b"<html><HEAD></HEAD>"), Some(12));
        assert_eq!(find_head_end(b"<html><head><meta>"), None);
    }

    #[test]
    fn facebook_path_from_url_skips_share_urls() {
        assert_eq!(
            facebook_path_from_url("https://www.facebook.com/share/p/abc/"),
            None
        );
    }

    #[test]
    fn facebook_share_target_rejects_external_urls_and_resolves_relative_canonicals() {
        let base = url::Url::parse("https://www.facebook.com/share/p/abc/").unwrap();
        assert_eq!(
            facebook_share_target(&base, "https://www.facebook.com/groups/1/posts/2"),
            Some("groups/1/posts/2".into())
        );
        assert_eq!(
            facebook_share_target(&base, "/groups/1/posts/2"),
            Some("groups/1/posts/2".into())
        );
        assert_eq!(
            facebook_share_target(&base, "https://evil.example/groups/1/posts/2"),
            None
        );
        assert_eq!(
            facebook_share_target(&base, "//evil.example/groups/1/posts/2"),
            None
        );
        assert_eq!(
            facebook_share_target(
                &base,
                "https://l.facebook.com/l.php?u=https%3A%2F%2Fevil.example"
            ),
            None
        );
    }

    #[test]
    fn only_facebooks_own_block_pages_are_rejected_as_share_targets() {
        use super::reject_blocked_target;
        use crate::error::FacebedError;

        for login in ["login/?next=%2Fshare%2Fp%2FA", "login.php?next=x", "login"] {
            let result = reject_blocked_target(login);
            assert!(matches!(result, Err(FacebedError::LoginWall(_))), "{login}");
        }
        for checkpoint in ["checkpoint/1501092823525282/?next=x", "recover/initiate"] {
            let result = reject_blocked_target(checkpoint);
            assert!(
                matches!(result, Err(FacebedError::Checkpointed)),
                "{checkpoint}"
            );
        }
        for post in [
            "login.nguyen/posts/1",
            "checkpointgames/posts/1",
            "recovery/videos/1",
            "groups/1/permalink/2/?next=/login/",
        ] {
            assert!(reject_blocked_target(post).is_ok(), "{post}");
        }
    }

    #[test]
    fn share_v_head_accepts_group_permalink() {
        assert!(is_post_like_share_target(
            "groups/sportsbook6vn/permalink/1351950440127367/?rdid=x"
        ));
        assert!(!is_group_landing_target(
            "groups/sportsbook6vn/permalink/1351950440127367/?rdid=x"
        ));
    }

    #[test]
    fn group_about_is_landing_target() {
        assert!(is_group_landing_target("groups/sportsbook6vn/about/"));
        assert!(is_group_landing_target("groups/sportsbook6vn/"));
        assert!(!is_group_landing_target(
            "groups/sportsbook6vn/permalink/1351950440127367/"
        ));
        assert!(!is_group_landing_target(
            "groups/sportsbook6vn/?multi_permalinks=1351950440127367"
        ));
    }

    #[test]
    fn share_resolve_rejects_group_landing() {
        assert!(!head_target_usable("groups/sportsbook6vn/about/", false));
        assert!(!share_resolution_usable("groups/sportsbook6vn/about/"));
    }

    #[test]
    fn share_v_head_accepts_reel() {
        assert!(head_target_usable("reel/123", true));
        assert!(head_target_usable("reel/123/?rdid=x&share_url=y", true));
        assert!(share_resolution_usable("reel/123"));
    }

    #[test]
    fn account_name_from_og_title() {
        let doc = Html::parse_document(
            r#"<html><head><meta property="og:title" content="Neyako | Facebook"></head></html>"#,
        );
        assert_eq!(extract_account_name(&doc, "").as_deref(), Some("Neyako"));
    }

    #[test]
    fn account_name_rejects_login_page() {
        let doc = Html::parse_document(
            "<html><head><title>Facebook - log in or sign up</title></head></html>",
        );
        assert_eq!(extract_account_name(&doc, ""), None);
    }

    #[test]
    fn cookie_probe_detects_checkpoint() {
        let doc = Html::parse_document("<html><head><title>Checkpoint</title></head></html>");
        assert_eq!(
            cookie_probe_blocked_reason("https://www.facebook.com/checkpoint/", "", &doc),
            Some("checkpoint redirect")
        );
    }

    #[test]
    fn login_wall_ignores_preloader_when_post_data_present() {
        let body = r#"<script>{"i18n_reaction_count":"1K","login_data":{}}</script>"#;
        let doc = Html::parse_document(body);
        assert!(!is_login_wall(&doc, body));
    }

    #[test]
    fn login_wall_detects_raw_login_preloader() {
        let body = r#"<script>{"queryName":"useCometLogInFormQuery","login_data":{}}</script>"#;
        let doc = Html::parse_document(body);
        assert!(is_login_wall(&doc, body));
    }

    #[test]
    fn account_name_from_current_user_initial_data() {
        let body = r#"
            <script>
            requireLazy(["CurrentUserInitialData"], function() {});
            {"ACCOUNT_ID":"1","USER_ID":"1","NAME":"Neyako Tran","SHORT_NAME":"Neyako"}
            </script>
        "#;
        let doc = Html::parse_document(body);
        assert_eq!(
            extract_account_name(&doc, body).as_deref(),
            Some("Neyako Tran")
        );
    }
}
