//! HTTP surface: the router, the catch-all embed handler, scrape-and-render,
//! and error responses. Path logic lives in `dispatch`, share/Activity
//! endpoints in `activity`, account racing in `race`.

use crate::crawler;
use crate::embed::{
    format_error_embed, format_full_post_embed, format_oversized_video_embed, format_redirect_page,
    format_reel_post_embed, format_timeout_embed,
};
use crate::error::FacebedError;
use crate::fetch::PENALIZED_ACCOUNTS;
use crate::notifier::Notifier;
use crate::parsers::comment::{self, CommentRead};
use crate::parsers::{
    json_post, photocom, reels, single_photo, stories, video_watch, ParsedPost, ParserCtx,
};
use crate::url_clean;
use activity::{activity_status, user_activity_status};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use dispatch::{is_share_path, select_kind, strip_comment_id, ParserKind};
use race::{resolve_share, scrape_with_accounts_raw};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};
use url::Url;

mod activity;
mod dispatch;
mod race;

#[derive(Default)]
pub struct Metrics {
    pub requests: std::sync::atomic::AtomicU64,
    pub errors: std::sync::atomic::AtomicU64,
}

#[derive(Clone)]
pub struct PendingEmbed {
    pub body: String,
    pub no_store: bool,
}

#[derive(Clone)]
pub enum PendingShare {
    Resolved {
        target: String,
        penalized: Vec<usize>,
    },
    NotFound,
    Error(String),
    Timeout,
}

#[derive(Clone)]
pub struct AppState {
    pub ctx: Arc<ParserCtx>,
    pub notifier: Notifier,
    pub embed_cache: Arc<std::sync::Mutex<crate::embed_cache::EmbedCache>>,
    pub fetch_limit: Arc<tokio::sync::Semaphore>,
    pub pending_activity:
        Arc<std::sync::Mutex<HashMap<String, tokio::sync::watch::Receiver<StatusCode>>>>,
    pub pending_embeds:
        Arc<std::sync::Mutex<HashMap<String, tokio::sync::watch::Receiver<Option<PendingEmbed>>>>>,
    pub pending_shares:
        Arc<std::sync::Mutex<HashMap<String, tokio::sync::watch::Receiver<Option<PendingShare>>>>>,
    pub metrics: Arc<Metrics>,
    pub started_at: Instant,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(root))
        .route("/oembed.json", get(oembed))
        .route("/favicon.ico", get(favicon))
        .route("/banner.png", get(banner))
        // Hyphenated names can't collide with a Facebook username.
        .route("/demo-post.webp", get(demo_post))
        .route("/demo-comment.webp", get(demo_comment))
        .route("/demo-quote.webp", get(demo_quote))
        .route("/healthz", get(healthz))
        .route("/api/v1/statuses/:id", get(activity_status))
        .route("/users/:username/statuses/:id", get(user_activity_status))
        .route("/*path", get(catch_all))
        .with_state(state)
}

// Assets are compiled in, so the binary needs no files beside it.
static INDEX_HTML: LazyLock<String> = LazyLock::new(|| {
    include_str!("../../assets/index.html").replace("{|CREDIT|}", crate::embed::credit())
});

/// The home page tells people to swap in this server's own domain, so it
/// names the host the request came in on.
async fn root(headers: HeaderMap) -> Response {
    let origin = request_origin(&headers);
    let host = origin
        .as_deref()
        .and_then(|origin| origin.split_once("://"))
        .map_or("this domain", |(_, host)| host);
    html_response(INDEX_HTML.replace("{|HOST|}", &crate::embed::escape_attr(host)))
}

async fn favicon() -> Response {
    static_asset(include_bytes!("../../assets/favicon.ico"), "image/x-icon")
}

async fn banner() -> Response {
    static_asset(include_bytes!("../../assets/banner.png"), "image/png")
}

async fn demo_post() -> Response {
    static_asset(include_bytes!("../../assets/demo-post.webp"), "image/webp")
}

async fn demo_comment() -> Response {
    static_asset(
        include_bytes!("../../assets/demo-comment.webp"),
        "image/webp",
    )
}

async fn demo_quote() -> Response {
    static_asset(include_bytes!("../../assets/demo-quote.webp"), "image/webp")
}

fn static_asset(bytes: &'static [u8], content_type: &'static str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static(content_type),
    );
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    (StatusCode::OK, headers, bytes).into_response()
}

fn html_response(body: String) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    (StatusCode::OK, headers, body).into_response()
}

fn json_response(body: String) -> Response {
    json_status_response(StatusCode::OK, body)
}

fn json_status_response(status: StatusCode, body: String) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    (status, headers, body).into_response()
}

fn busy_response() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::RETRY_AFTER,
        HeaderValue::from_static("2"),
    );
    (StatusCode::SERVICE_UNAVAILABLE, headers, "busy").into_response()
}

#[derive(serde::Deserialize)]
struct OEmbedParams {
    #[serde(default)]
    author: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default, rename = "type")]
    kind: String,
}

async fn oembed(axum::extract::Query(p): axum::extract::Query<OEmbedParams>) -> Response {
    match build_oembed_json(&p.author, &p.title, &p.url, &p.kind) {
        Some(body) => json_response(body),
        None => (StatusCode::BAD_REQUEST, "url must be a Facebook post").into_response(),
    }
}

/// Public liveness probe. Reports counts only: account labels and which
/// cookie is cooling down are operator details, visible in the logs.
async fn healthz(State(state): State<AppState>) -> Response {
    use std::sync::atomic::Ordering::Relaxed;

    let jar = state.ctx.fetcher.cookies().load();
    let cooling = (0..jar.len()).filter(|&i| jar.in_cooldown(i)).count();
    let body = build_healthz_json(
        state.started_at.elapsed().as_secs(),
        state.metrics.requests.load(Relaxed),
        state.metrics.errors.load(Relaxed),
        jar.len(),
        cooling,
    );
    json_response(body)
}

/// Build the oEmbed 1.0 document Discord reads to render the author/provider
/// line. Kept pure (no extractors) so it is unit-testable.
/// The embeds only ever link a Facebook post here, so any other `url` is
/// someone minting facebed-branded oEmbed documents; refuse it. Text is
/// capped for the same reason (real labels are a name or a reaction line).
fn build_oembed_json(engagement: &str, title: &str, url: &str, kind: &str) -> Option<String> {
    const MAX_CHARS: usize = 300;
    if !url_clean::is_facebook_page_url(url) {
        return None;
    }
    let cap = |s: &str| s.chars().take(MAX_CHARS).collect::<String>();
    let (engagement, title) = (cap(engagement), cap(title));
    let kind = match kind {
        "video" | "photo" | "rich" => kind,
        _ => "link",
    };
    serde_json::json!({
        "version": "1.0",
        "type": kind,
        "provider_name": crate::embed::credit(),
        "provider_url": url,
        "author_name": engagement,
        "author_url": url,
        "title": title,
    })
    .to_string()
    .into()
}

fn build_healthz_json(
    uptime_secs: u64,
    requests: u64,
    errors: u64,
    accounts: usize,
    accounts_in_cooldown: usize,
) -> String {
    serde_json::json!({
        "status": "ok",
        "uptime_secs": uptime_secs,
        "requests": requests,
        "errors": errors,
        "cookie_accounts": accounts,
        "accounts_in_cooldown": accounts_in_cooldown,
    })
    .to_string()
}

fn no_store_html_response(body: String) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    headers.insert(
        axum::http::header::PRAGMA,
        HeaderValue::from_static("no-cache"),
    );
    (StatusCode::OK, headers, body).into_response()
}

async fn catch_all(
    State(state): State<AppState>,
    axum::extract::Path(mut path): axum::extract::Path<String>,
    raw_query: axum::extract::RawQuery,
    headers: HeaderMap,
) -> Response {
    if let Some(q) = raw_query.0 {
        if !q.is_empty() {
            path = format!("{path}?{q}");
        }
    }
    let ua = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let is_bot = crawler::is_crawler(ua);
    let activity_origin = request_origin(&headers);
    debug!(path = %path, bot = is_bot, ua = %ua, "request");
    let started = Instant::now();

    // crawler gate
    if !is_bot {
        let target = url_clean::ensure_absolute(&path);
        let target = if url_clean::is_facebook_page_url(&target) {
            target
        } else {
            String::from("https://www.facebook.com/")
        };
        let body = format_redirect_page(&target);
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            axum::http::header::LOCATION,
            HeaderValue::from_str(&target).unwrap_or_else(|_| HeaderValue::from_static("/")),
        );
        hdrs.insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        return (StatusCode::MOVED_PERMANENTLY, hdrs, body).into_response();
    }

    // share link resolve
    let mut working = path.clone();
    let mut share_penalized = Vec::new();
    if let Some(wrapped) = url_clean::extract_share_url(&working) {
        working = wrapped;
    }
    if is_share_path(&working) {
        let share_path = url_clean::clean_path(&working);
        let mut rx = match start_share_resolve(&state, &share_path, &working) {
            Ok(ShareJoin::Cached(resolved)) => {
                working = resolved;
                None
            }
            Ok(ShareJoin::Inflight(rx)) => Some(rx),
            Err(()) => return busy_response(),
        };
        if let Some(rx) = rx.as_mut() {
            let outcome = if rx.borrow().is_none() {
                let remaining = DISCORD_RESPONSE_BUDGET.saturating_sub(started.elapsed());
                if tokio::time::timeout(remaining, rx.changed()).await.is_err() {
                    PendingShare::Timeout
                } else {
                    rx.borrow().clone().unwrap_or(PendingShare::Timeout)
                }
            } else {
                rx.borrow().clone().unwrap_or(PendingShare::Timeout)
            };
            match outcome {
                PendingShare::Resolved { target, penalized } => {
                    working = target;
                    share_penalized = penalized;
                }
                PendingShare::NotFound => {
                    return html_response(format_error_embed(
                        &url_clean::ensure_absolute(&working),
                        "C",
                    ));
                }
                PendingShare::Error(body) => return html_response(body),
                PendingShare::Timeout => {
                    return no_store_html_response(format_timeout_embed(
                        &url_clean::ensure_absolute(&working),
                    ));
                }
            }
        }
    }

    // strip tracking AFTER share resolve
    let (working, kind) = dispatch::route(&url_clean::clean_path(&working));
    let Some(kind) = kind else {
        return html_response(format_error_embed(
            &url_clean::ensure_absolute(&working),
            "C",
        ));
    };

    debug!(working = %working, kind = ?kind, "dispatch");
    let request = PostRequest {
        path: &working,
        kind,
        activity_origin: activity_origin.as_deref(),
    };
    PENALIZED_ACCOUNTS
        .scope(
            share_penalized,
            process_with_deadline(&state, request, started),
        )
        .await
}

fn request_origin(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(axum::http::header::HOST)?.to_str().ok()?.trim();
    let mut forwarded_proto = headers.get_all("x-forwarded-proto").iter();
    let scheme = match forwarded_proto.next() {
        Some(value) => {
            if forwarded_proto.next().is_some() {
                return None;
            }
            value.to_str().ok()?.trim()
        }
        None => "https",
    };
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let parsed = Url::parse(&format!("{scheme}://{host}")).ok()?;
    if parsed.host_str().is_none()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

#[derive(Clone, Copy)]
struct PostRequest<'a> {
    path: &'a str,
    kind: ParserKind,
    activity_origin: Option<&'a str>,
}

impl PostRequest<'_> {
    fn cache_key(&self) -> String {
        let path = url_clean::cache_path(self.path);
        match self.activity_origin {
            Some(origin) => format!("{origin}\n{path}"),
            None => path,
        }
    }
}

/// Removes a singleflight entry when its worker exits (normally or via panic),
/// so a failed task can never leave a dead receiver wedged in the map.
pub(super) struct PendingGuard<V> {
    map: Arc<std::sync::Mutex<HashMap<String, V>>>,
    key: String,
}

impl<V> PendingGuard<V> {
    pub(super) fn new(map: Arc<std::sync::Mutex<HashMap<String, V>>>, key: String) -> Self {
        Self { map, key }
    }
}

impl<V> Drop for PendingGuard<V> {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.map.lock() {
            pending.remove(&self.key);
        }
    }
}

enum ShareJoin {
    Cached(String),
    Inflight(tokio::sync::watch::Receiver<Option<PendingShare>>),
}

fn start_share_resolve(state: &AppState, share_path: &str, working: &str) -> Result<ShareJoin, ()> {
    let mut pending = state.pending_shares.lock().map_err(|_| ())?;
    if let Ok(mut cache) = state.embed_cache.lock() {
        if let Some(resolved) = cache.get_share(share_path, Instant::now()) {
            return Ok(ShareJoin::Cached(resolved));
        }
    }
    if let Some(rx) = pending.get(share_path) {
        return Ok(ShareJoin::Inflight(rx.clone()));
    }
    let permit = state
        .fetch_limit
        .clone()
        .try_acquire_owned()
        .map_err(|_| ())?;
    let (tx, rx) = tokio::sync::watch::channel(None);
    pending.insert(share_path.to_owned(), rx.clone());
    drop(pending);

    let state = state.clone();
    let share_path = share_path.to_owned();
    let working = working.to_owned();
    tokio::spawn(async move {
        let _guard = PendingGuard::new(state.pending_shares.clone(), share_path.clone());
        let result =
            tokio::time::timeout(DISCORD_RESPONSE_BUDGET, resolve_share(&state, &working)).await;
        // Release the permit before publishing to the cache or waking callers
        // so neither a fresh cache-hit caller nor a woken waiter can hit a
        // transient 503 when acquiring its permit for `start_embed_scrape`.
        drop(permit);
        let outcome = match result {
            Err(_) => {
                warn!(
                    path = %working,
                    budget_ms = DISCORD_RESPONSE_BUDGET.as_millis(),
                    "share resolve exceeded Discord response budget"
                );
                PendingShare::Timeout
            }
            Ok(Ok((Some(target), penalized))) => {
                if let Ok(mut cache) = state.embed_cache.lock() {
                    cache.insert_share(share_path, target.clone(), Instant::now());
                }
                PendingShare::Resolved { target, penalized }
            }
            Ok(Ok((None, _))) => PendingShare::NotFound,
            Ok(Err(e)) => PendingShare::Error(error_embed_body(&state, &working, e)),
        };
        drop(_guard);
        let _ = tx.send(Some(outcome));
    });

    Ok(ShareJoin::Inflight(rx))
}

enum EmbedJoin {
    Cached(String),
    Inflight(tokio::sync::watch::Receiver<Option<PendingEmbed>>),
}

fn start_embed_scrape(state: &AppState, request: PostRequest<'_>) -> Result<EmbedJoin, ()> {
    let cache_key = request.cache_key();
    let mut pending = state.pending_embeds.lock().map_err(|_| ())?;
    // Check under the pending lock so a completing scrape cannot slip between
    // the cache lookup and registering its replacement.
    if let Ok(mut cache) = state.embed_cache.lock() {
        if let Some(body) = cache.get(&cache_key, Instant::now()) {
            return Ok(EmbedJoin::Cached(body));
        }
    }
    if let Some(rx) = pending.get(&cache_key) {
        return Ok(EmbedJoin::Inflight(rx.clone()));
    }
    let permit = state
        .fetch_limit
        .clone()
        .try_acquire_owned()
        .map_err(|_| ())?;
    let (tx, rx) = tokio::sync::watch::channel(None);
    pending.insert(cache_key.clone(), rx.clone());
    drop(pending);

    let state = state.clone();
    let path = request.path.to_owned();
    let kind = request.kind;
    let activity_origin = request.activity_origin.map(str::to_owned);
    // Preserve the initiating caller's deadline so optional post-scrape lookups
    // (video size probe, profile handle) stay capped by its remaining budget,
    // while the shared scrape itself gets a fresh budget from admission.
    let caller_deadline = crate::fetch::RESPONSE_DEADLINE.try_with(|d| *d).ok();
    let penalized = PENALIZED_ACCOUNTS.try_with(Vec::clone).unwrap_or_default();

    tokio::spawn(async move {
        let _permit = permit;
        let _guard = PendingGuard::new(state.pending_embeds.clone(), cache_key.clone());
        // Give the shared worker a full budget from admission so a caller that
        // already spent seconds on share resolution cannot starve a fresh
        // direct request coalesced onto the same scrape. Each caller still
        // enforces its own remaining budget via `process_with_deadline`.
        let started = Instant::now();
        let deadline = started + DISCORD_RESPONSE_BUDGET;
        let outcome = tokio::time::timeout(
            DISCORD_RESPONSE_BUDGET,
            crate::fetch::RESPONSE_DEADLINE.scope(deadline, async {
                let scrape = scrape_with_accounts_raw(&state, &path, kind);
                let (mut post, lookup_author_id, winner) =
                    match PENALIZED_ACCOUNTS.scope(penalized, scrape).await {
                        Ok(scraped) => scraped,
                        Err(e) => {
                            return PendingEmbed {
                                body: error_embed_body(&state, &path, e),
                                no_store: false,
                            };
                        }
                    };
                let render_started = Instant::now();
                let req = PostRequest {
                    path: &path,
                    kind,
                    activity_origin: activity_origin.as_deref(),
                };
                let body = resolve_and_render(
                    &state,
                    &mut post,
                    lookup_author_id.as_deref(),
                    winner,
                    req,
                    caller_deadline.map_or(deadline, |c| deadline.min(c)),
                )
                .await;
                if let Ok(mut cache) = state.embed_cache.lock() {
                    let now = Instant::now();
                    cache.insert(&cache_key, body.clone(), &post, now);
                    if activity_origin.is_some() && crate::activity::eligible(&post) {
                        if let Some(id) = crate::activity::status_id(&post.url) {
                            cache.insert_activity(&id, post.clone(), now);
                        }
                        if let Some(routed_id) =
                            crate::activity::status_id(&url_clean::ensure_absolute(&path))
                        {
                            cache.insert_activity(&routed_id, post, now);
                        }
                    }
                }
                debug!(
                    path = %path,
                    kind = ?kind,
                    render_ms = render_started.elapsed().as_millis(),
                    total_ms = started.elapsed().as_millis(),
                    "embed rendered"
                );
                PendingEmbed {
                    body,
                    no_store: false,
                }
            }),
        )
        .await
        .unwrap_or_else(|_| {
            warn!(
                path = %path,
                budget_ms = DISCORD_RESPONSE_BUDGET.as_millis(),
                "full scrape exceeded Discord response budget"
            );
            PendingEmbed {
                body: format_timeout_embed(&url_clean::ensure_absolute(&path)),
                no_store: true,
            }
        });
        let _ = tx.send(Some(outcome));
    });

    Ok(EmbedJoin::Inflight(rx))
}

async fn process(state: &AppState, request: PostRequest<'_>) -> Response {
    let path = request.path;
    state
        .metrics
        .requests
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let mut rx = match start_embed_scrape(state, request) {
        Ok(EmbedJoin::Cached(body)) => {
            debug!(path = %path, cached = true, "embed cache hit");
            return html_response(body);
        }
        Ok(EmbedJoin::Inflight(rx)) => rx,
        Err(()) => return busy_response(),
    };

    if rx.borrow().is_none() && rx.changed().await.is_err() {
        return no_store_html_response(format_timeout_embed(&url_clean::ensure_absolute(path)));
    }
    let Some(done) = rx.borrow().clone() else {
        return no_store_html_response(format_timeout_embed(&url_clean::ensure_absolute(path)));
    };
    if done.no_store {
        no_store_html_response(done.body)
    } else {
        html_response(done.body)
    }
}

// Discord's embed crawler aborts ~10.0s after fetch start (measured 2026-07-16
// by bisecting delayed-OG responses in a live channel: <=9.4s rendered every
// time, 9.5-9.6s was flaky, >=9.7s never rendered). 8500ms keeps the whole
// response inside the reliable zone with margin for edge/origin latency.
const DISCORD_RESPONSE_BUDGET: Duration = Duration::from_millis(8500);

/// Skip the video Content-Length probe once the request is this old. The
/// probe is a serial ~0.6s HEAD whose only effect is downgrading >25 MB
/// videos to a thumbnail embed; past this point the remaining crawler
/// budget matters more than that fallback.
const VIDEO_PROBE_SKIP_AFTER: Duration = Duration::from_millis(6000);

async fn process_with_deadline(
    state: &AppState,
    request: PostRequest<'_>,
    started: Instant,
) -> Response {
    let path = request.path;
    let elapsed = started.elapsed();
    let full_scrape = crate::fetch::RESPONSE_DEADLINE
        .scope(started + DISCORD_RESPONSE_BUDGET, process(state, request));
    tokio::pin!(full_scrape);

    if let Some(remaining) = DISCORD_RESPONSE_BUDGET.checked_sub(elapsed) {
        match tokio::time::timeout(remaining, &mut full_scrape).await {
            Ok(response) => {
                return response;
            }
            Err(_) => {
                warn!(
                    path = %path,
                    budget_ms = DISCORD_RESPONSE_BUDGET.as_millis(),
                    "full scrape exceeded Discord response budget"
                );
            }
        }
    }

    warn!(
        path = %path,
        elapsed_ms = started.elapsed().as_millis(),
        "rendering timeout embed"
    );
    no_store_html_response(format_timeout_embed(&url_clean::ensure_absolute(path)))
}

async fn run_parser(
    state: &AppState,
    path: &str,
    kind: ParserKind,
) -> Result<(ParsedPost, Option<String>), FacebedError> {
    let with_lookup = |post: ParsedPost| {
        let lookup_id = post
            .author_handle
            .is_none()
            .then(|| post.author_id.clone())
            .flatten();
        (post, lookup_id)
    };
    match kind {
        ParserKind::JsonPost => json_post::process_draft(&state.ctx, path).await,
        ParserKind::SinglePhoto => single_photo::process(&state.ctx, path)
            .await
            .map(with_lookup),
        ParserKind::Photocom => photocom::process(&state.ctx, path).await.map(with_lookup),
        ParserKind::Reels => reels::process(&state.ctx, path).await.map(with_lookup),
        ParserKind::Watch => video_watch::process(&state.ctx, path)
            .await
            .map(with_lookup),
        ParserKind::Stories => stories::process(&state.ctx, path).await.map(with_lookup),
        ParserKind::Comment => {
            // Scoped: a parsed page is not `Send`, so it cannot live across
            // the second read.
            let (stripped, fallback) = {
                let page = match comment::process(&state.ctx, path).await? {
                    CommentRead::Found(post) => return Ok(with_lookup(*post)),
                    CommentRead::Missing(page) => page,
                };
                // Comment absent from SSR HTML — embed the underlying post
                // instead of erroring with C.
                let stripped = strip_comment_id(path);
                let Some(fallback) = select_kind(&stripped) else {
                    return Err(FacebedError::no_data(format!(
                        "comment not in server-rendered HTML for {path} (ccn)"
                    )));
                };
                debug!(
                    path = %stripped,
                    kind = ?fallback,
                    "comment not in server-rendered HTML; falling back to post embed (ccn)"
                );
                if matches!(fallback, ParserKind::JsonPost) {
                    if let Some(post) =
                        json_post::parse_comment_parent(&state.ctx, &stripped, &page)
                    {
                        return Ok(post);
                    }
                }
                (stripped, fallback)
            };
            Box::pin(run_parser(state, &stripped, fallback)).await
        }
    }
}

/// Discord's media proxy refuses to inline videos larger than ~25 MB, leaving
/// the user with an empty player. When the first video is over this limit
/// (`Fetcher::video_exceeds`), fall back to a thumbnail + caption + link embed
/// instead of an `og:video`.
const DISCORD_VIDEO_BYTE_LIMIT: u64 = 25 * 1024 * 1024;

fn render(post: &ParsedPost, tz: i32, request: PostRequest<'_>) -> String {
    // Reels/Watch always render as a video card. For mixed-media JsonPosts (video
    // + images), prefer the image-grid embed so Discord can show the photos and
    // text — Discord only renders one og:video per embed anyway, so the video
    // alone hid the rest of the post.
    let force_reel = matches!(request.kind, ParserKind::Reels | ParserKind::Watch);
    let video_only = !post.video_links.is_empty() && post.image_links.is_empty();
    if force_reel || video_only {
        format_reel_post_embed(post, tz, request.activity_origin)
    } else {
        format_full_post_embed(post, tz, request.activity_origin)
    }
}

/// Resolve an optional author vanity handle, check the video size and
/// fetch a cut-short photo grid concurrently so they never stack serially.
async fn resolve_and_render(
    state: &AppState,
    post: &mut ParsedPost,
    lookup_author_id: Option<&str>,
    winner: Option<usize>,
    request: PostRequest<'_>,
    lookup_deadline: Instant,
) -> String {
    let tz = state.ctx.config.load().timezone;
    let needs_video_probe = post.video_links.first().filter(|_| {
        matches!(request.kind, ParserKind::Reels | ParserKind::Watch) || post.image_links.is_empty()
    });
    let probes_video = needs_video_probe.is_some();
    let remaining = lookup_deadline.saturating_duration_since(Instant::now());
    let allow_video_probe = remaining > DISCORD_RESPONSE_BUDGET - VIDEO_PROBE_SKIP_AFTER;
    let probe_url = needs_video_probe.filter(|_| {
        if !allow_video_probe {
            debug!(
                url = %post.url,
                remaining_ms = remaining.as_millis(),
                "skipping video size probe; rendering inline video embed"
            );
        }
        allow_video_probe
    });

    let handle_fut = async {
        match lookup_author_id {
            Some(author_id) => {
                let fut = crate::fetch::ACCOUNT_OVERRIDE
                    .scope(winner, state.ctx.fetcher.resolve_profile_handle(author_id));
                crate::fetch::RESPONSE_DEADLINE
                    .scope(lookup_deadline, fut)
                    .await
            }
            None => None,
        }
    };
    let size_fut = async {
        match probe_url {
            Some(video_url) => {
                state
                    .ctx
                    .fetcher
                    .video_exceeds(video_url, DISCORD_VIDEO_BYTE_LIMIT)
                    .await
            }
            None => None,
        }
    };

    let photo_set = post
        .missing_photo_set()
        .filter(|_| request.activity_origin.is_some() && crate::activity::eligible(post))
        .map(str::to_owned);
    let photos_fut = crate::fetch::RESPONSE_DEADLINE.scope(
        lookup_deadline,
        race::missing_photos(state, photo_set.as_deref(), winner),
    );

    let (resolved_handle, oversized, photos) = tokio::join!(handle_fut, size_fut, photos_fut);
    if let Some(handle) = resolved_handle {
        post.author_handle = Some(handle);
    }
    post.add_photos(photos);

    if !probes_video {
        return render(post, tz, request);
    }
    let Some(oversized) = oversized else {
        // Server didn't advertise Content-Length — assume it's fine and let
        // Discord try. Better to attempt the inline than silently downgrade
        // every video where FB omits the header.
        debug!(
            url = %post.url,
            "video size unavailable; rendering inline video embed"
        );
        return render(post, tz, request);
    };
    if !oversized {
        return render(post, tz, request);
    }
    debug!(
        url = %post.url,
        limit = DISCORD_VIDEO_BYTE_LIMIT,
        "video oversized for Discord media proxy — falling back to thumbnail embed"
    );
    format_oversized_video_embed(post, tz, request.activity_origin)
}

fn error_embed_body(state: &AppState, path: &str, e: FacebedError) -> String {
    state
        .metrics
        .errors
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let url = url_clean::ensure_absolute(path);
    let code = e.error_code();
    match &e {
        FacebedError::NoData(msg) | FacebedError::LoginWall(msg) => {
            debug!(path = %path, "no data: {}", msg);
        }
        FacebedError::Parse {
            message,
            html,
            url: u,
        } => {
            error!(path = %path, error = %message, "parser bug");
            let page_url = u.clone().unwrap_or_else(|| url.clone());
            let warn_msg = format!("🚨 **ParseException** for `{path}`\n{page_url}\n`{message}`");
            if let Some(h) = html {
                let safe = path
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                    .take(80)
                    .collect::<String>();
                state.notifier.warn(
                    warn_msg,
                    Some((format!("{safe}.html"), h.clone().into_bytes())),
                );
            } else {
                state.notifier.warn(warn_msg, None);
            }
        }
        _ => {
            warn!(path = %path, error = %e, "unclassified error");
        }
    }
    format_error_embed(&url, code)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{AppState, Metrics};
    use std::sync::Arc;
    use std::time::Instant;

    pub(crate) fn test_state() -> AppState {
        let config = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::config::Config::default(),
        ));
        let cookies = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::cookies::CookieJar::empty(),
        ));
        let fetcher = Arc::new(crate::fetch::Fetcher::new(cookies).expect("test fetcher"));
        let notifier = crate::notifier::Notifier::new(String::new(), fetcher.client().clone());
        let ctx = Arc::new(crate::parsers::ParserCtx { fetcher, config });

        AppState {
            ctx,
            notifier,
            embed_cache: Arc::new(std::sync::Mutex::new(
                crate::embed_cache::EmbedCache::default(),
            )),
            fetch_limit: Arc::new(tokio::sync::Semaphore::new(0)),
            pending_activity: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pending_embeds: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pending_shares: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            metrics: Arc::new(Metrics::default()),
            started_at: Instant::now(),
        }
    }

    pub(crate) fn activity_post() -> crate::parsers::ParsedPost {
        crate::parsers::ParsedPost {
            author_name: "Author".into(),
            author_id: None,
            author_handle: Some("example.author".into()),
            author_avatar_url: None,
            context: None,
            text: "Post".into(),
            allow_discord_markdown: false,
            image_links: vec!["https://img.example/post.jpg".into()],
            url: "https://www.facebook.com/groups/example/posts/123".into(),
            date: 0,
            likes: "null".into(),
            top_reaction_ids: Vec::new(),
            comments: "null".into(),
            shares: "null".into(),
            video_links: Vec::new(),
            thumbnail: None,
            photo_set: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{activity_post, test_state};
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Request, StatusCode};

    use std::time::Instant;
    use tower::ServiceExt;
    #[tokio::test]
    async fn bot_request_selects_matching_origin_over_other_and_legacy_cache() {
        // Given
        let state = test_state();
        let path = "groups/example/posts/123";
        {
            let mut cache = state.embed_cache.lock().expect("embed cache");
            cache.insert(
                &format!("https://origin-a.example\n{path}"),
                "origin-a cached HTML".into(),
                &activity_post(),
                Instant::now(),
            );
            cache.insert(
                &format!("https://origin-b.example\n{path}"),
                "origin-b cached HTML".into(),
                &activity_post(),
                Instant::now(),
            );
            cache.insert(
                path,
                "legacy cached HTML".into(),
                &activity_post(),
                Instant::now(),
            );
        }
        let request = Request::builder()
            .uri(format!("/{path}"))
            .header(header::HOST, "origin-b.example")
            .header("x-forwarded-proto", "https")
            .header(header::USER_AGENT, "Discordbot/2.0")
            .body(Body::empty())
            .expect("bot request");

        // When
        let response = router(state)
            .oneshot(request)
            .await
            .expect("route response");

        // Then
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("cached response body");
        assert_eq!(&body[..], b"origin-b cached HTML");
    }

    #[tokio::test]
    async fn home_page_names_the_request_host() {
        let request = Request::builder()
            .uri("/")
            .header(header::HOST, "fb.example.org:8443")
            .body(Body::empty())
            .expect("home request");

        let response = router(test_state())
            .oneshot(request)
            .await
            .expect("route response");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("home body");
        let html = std::str::from_utf8(&body).expect("utf-8 home page");

        assert!(html.contains("Replace facebook.com with fb.example.org:8443 in any link."));
        assert!(!html.contains("{|"));
    }

    #[tokio::test]
    async fn slugged_photo_request_uses_photo_php_cache_key() {
        let state = test_state();
        let normalized = "photo.php?fbid=29046668624922185&set=a.228654573816974&hpir=1";
        state.embed_cache.lock().expect("embed cache").insert(
            normalized,
            "slugged photo cached HTML".into(),
            &activity_post(),
            Instant::now(),
        );
        let request = Request::builder()
            .uri("/shinantori/photos/claude-code-output-style/29046668624922185/?set=a.228654573816974&hpir=1")
            .header(header::USER_AGENT, "Discordbot/2.0")
            .body(Body::empty())
            .expect("slugged photo request");

        let response = router(state)
            .oneshot(request)
            .await
            .expect("route response");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("cached response body");

        assert_eq!(&body[..], b"slugged photo cached HTML");
    }

    #[test]
    fn request_origin_uses_forwarded_https_host() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::HOST,
            axum::http::HeaderValue::from_static("facebed.example"),
        );
        headers.insert(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("https"),
        );

        assert_eq!(
            request_origin(&headers).as_deref(),
            Some("https://facebed.example")
        );
    }

    #[test]
    fn request_origin_rejects_authority_with_userinfo_path_or_query() {
        for host in [
            "attacker@facebed.example",
            "facebed.example/hidden",
            "facebed.example?next=hidden",
        ] {
            // Given
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                axum::http::header::HOST,
                axum::http::HeaderValue::from_static(host),
            );

            // When
            let origin = request_origin(&headers);

            // Then
            assert_eq!(origin, None, "host must be rejected: {host}");
        }
    }

    #[test]
    fn request_origin_rejects_unsupported_forwarded_proto() {
        // Given
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::HOST,
            axum::http::HeaderValue::from_static("facebed.example"),
        );
        headers.insert(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("ftp"),
        );

        // When
        let origin = request_origin(&headers);

        // Then
        assert_eq!(origin, None);
    }

    #[test]
    fn request_origin_rejects_multi_valued_forwarded_proto() {
        // Given
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::HOST,
            axum::http::HeaderValue::from_static("facebed.example"),
        );
        headers.append(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("https"),
        );
        headers.append(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("http"),
        );

        // When
        let origin = request_origin(&headers);

        // Then
        assert_eq!(origin, None);
    }

    #[test]
    fn activity_eligibility_accepts_facebook_posts_with_any_media_type() {
        let post = activity_post();

        assert!(crate::activity::eligible(&post));

        let mut mixed = post;
        mixed
            .video_links
            .push("https://video.example/post.mp4".into());
        assert!(crate::activity::eligible(&mixed));

        mixed.url = "https://example.com/not-facebook".into();
        assert!(!crate::activity::eligible(&mixed));
    }

    #[tokio::test]
    async fn humans_are_redirected_even_for_type_3_photo_links() {
        let response = router(test_state())
            .oneshot(
                Request::builder()
                    .uri("/photo.php?fbid=1&set=a.2&type=3")
                    .header(header::USER_AGENT, "Mozilla/5.0 (iPhone)")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
    }

    #[test]
    fn healthz_json_reports_counters_and_accounts() {
        let json = build_healthz_json(42, 7, 1, 2, 1);
        assert!(json.contains(r#""status":"ok""#));
        assert!(json.contains(r#""uptime_secs":42"#));
        assert!(json.contains(r#""requests":7"#));
        assert!(json.contains(r#""errors":1"#));
        assert!(json.contains(r#""cookie_accounts":2"#));
        assert!(json.contains(r#""accounts_in_cooldown":1"#));
        assert!(!json.contains("label"));
    }

    #[test]
    fn oembed_json_has_author_and_provider() {
        let json =
            build_oembed_json("❤️ 19", "Jane Doe", "https://www.facebook.com/x", "video").unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["author_name"], "❤️ 19");
        assert_eq!(value["title"], "Jane Doe");
        assert_eq!(value["provider_name"], "facebed on Rust");
        assert_eq!(value["type"], "video");
    }

    #[test]
    fn oembed_json_defaults_unknown_type_to_link() {
        let json = build_oembed_json("❤️ 1", "A", "https://www.facebook.com/x", "garbage").unwrap();
        assert!(json.contains(r#""type":"link""#));
    }

    #[tokio::test]
    async fn concurrent_direct_embed_requests_coalesce_to_one_scrape() {
        let state = test_state();
        state.fetch_limit.add_permits(1);
        let req = PostRequest {
            path: "groups/example/posts/123",
            kind: ParserKind::JsonPost,
            activity_origin: Some("https://facebed.example"),
        };
        let first = match start_embed_scrape(&state, req) {
            Ok(EmbedJoin::Inflight(rx)) => rx,
            _ => panic!("first cold request must start an in-flight scrape"),
        };
        assert_eq!(state.fetch_limit.available_permits(), 0);
        let second = match start_embed_scrape(&state, req) {
            Ok(EmbedJoin::Inflight(rx)) => rx,
            _ => panic!("concurrent request for same key must join in-flight scrape"),
        };
        assert!(first.same_channel(&second));
        assert_eq!(state.pending_embeds.lock().unwrap().len(), 1);
        let other = PostRequest {
            path: "groups/example/posts/999",
            kind: ParserKind::JsonPost,
            activity_origin: Some("https://facebed.example"),
        };
        assert!(start_embed_scrape(&state, other).is_err());
    }

    #[test]
    fn pending_guard_cleans_up_on_unwind() {
        let map = Arc::new(std::sync::Mutex::new(HashMap::new()));
        map.lock().unwrap().insert("k".to_owned(), 1u8);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = PendingGuard::new(map.clone(), "k".to_owned());
            panic!("simulated worker panic");
        }));
        assert!(result.is_err());
        assert!(!map.lock().unwrap().contains_key("k"));
    }

    #[tokio::test]
    async fn concurrent_cold_share_requests_coalesce_to_one_resolution() {
        let state = test_state();
        state.fetch_limit.add_permits(1);
        let first = match start_share_resolve(&state, "share/p/tokenA", "share/p/tokenA/?rdid=1") {
            Ok(ShareJoin::Inflight(rx)) => rx,
            _ => panic!("first cold share request must start an in-flight resolution"),
        };
        assert_eq!(state.fetch_limit.available_permits(), 0);
        let second = match start_share_resolve(&state, "share/p/tokenA", "share/p/tokenA/?rdid=2") {
            Ok(ShareJoin::Inflight(rx)) => rx,
            _ => panic!("concurrent request for same share token must join in-flight resolution"),
        };
        assert!(first.same_channel(&second));
        assert_eq!(state.pending_shares.lock().unwrap().len(), 1);
        assert!(start_share_resolve(&state, "share/p/tokenB", "share/p/tokenB").is_err());
    }

    #[tokio::test]
    async fn discordbot_share_links_reuse_resolved_canonical_embed_cache() {
        let state = test_state();
        let canonical = "groups/example/posts/123";
        let now = Instant::now();
        {
            let mut cache = state.embed_cache.lock().unwrap();
            cache.insert_share(
                "share/p/tokenB".into(),
                format!("{canonical}?rdid=tracking123"),
                now,
            );
            cache.insert(
                &format!("https://facebed.example\n{canonical}"),
                "canonical embed HTML".into(),
                &activity_post(),
                now,
            );
        }
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/share/p/tokenB")
                    .header(header::HOST, "facebed.example")
                    .header("x-forwarded-proto", "https")
                    .header(header::USER_AGENT, "Discordbot/2.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"canonical embed HTML");
    }

    #[test]
    fn oembed_refuses_non_facebook_urls_and_caps_text() {
        assert!(build_oembed_json("a", "b", "https://evil.example/x", "link").is_none());
        let long = "x".repeat(5000);
        let json = build_oembed_json(&long, &long, "https://www.facebook.com/x", "link").unwrap();
        assert!(json.len() < 1000);
    }
}
