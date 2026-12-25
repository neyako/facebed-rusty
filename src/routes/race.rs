//! Racing cookie accounts (and guest) for one scrape, and account health.

use super::dispatch::{scope_key, ParserKind};
use super::{run_parser, AppState, DISCORD_RESPONSE_BUDGET};
use crate::cookies::NOTIFY_FAILURE_THRESHOLD;
use crate::error::{FacebedError, FacebedResult};
use crate::fetch::{ACCOUNT_OVERRIDE, PARTIAL_STREAM_DEADLINE, PENALIZED_ACCOUNTS};
use crate::parsers::{photo_set, ParsedPost};
use crate::url_clean;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// A scrape attempt still running after this long is almost certainly a
/// Facebook slow-drip (~0.3 MB/s instead of ~2 MB/s, roughly 1 in 5 reads in a
/// 2026-09-29 prod sample; the same URL re-requested is usually fast). A 3 MB
/// reel page in slow mode takes ~10s, past Discord's crawler cutoff. Healthy
/// attempts finish in 1.3-2.7s.
const ACCOUNT_HEDGE_AFTER: Duration = Duration::from_millis(3000);

/// A new attempt needs about this long to finish; don't start one (hedge or
/// failover) that cannot beat the response deadline. Keeps a request to at
/// most one hedge round instead of piling multi-MB fetches onto one permit.
const ATTEMPT_MIN_REMAINING: Duration = Duration::from_millis(3000);

/// Resolve a share link, penalizing the accounts Facebook blocked. Also
/// returns those, for [`PENALIZED_ACCOUNTS`].
pub(super) async fn resolve_share(
    state: &AppState,
    path: &str,
) -> FacebedResult<(Option<String>, Vec<usize>)> {
    let mut penalized = Vec::new();
    let on_blocked = |account, e: &FacebedError| {
        penalize_account(state, account, e);
        penalized.push(account);
    };
    let resolved = crate::fetch::resolve_share_link(&state.ctx.fetcher, path, on_blocked).await?;
    Ok((resolved, penalized))
}

/// Scrape one post, racing cookie accounts (see [`race_identities`]), then
/// resolve its optional author handle and missing photos using the winning
/// identity.
pub(super) async fn scrape_with_accounts(
    state: &AppState,
    path: &str,
    kind: ParserKind,
) -> Result<ParsedPost, FacebedError> {
    let (mut post, lookup_author_id, winner) = scrape_with_accounts_raw(state, path, kind).await?;
    let handle_fut = async {
        match lookup_author_id {
            Some(author_id) => {
                ACCOUNT_OVERRIDE
                    .scope(winner, state.ctx.fetcher.resolve_profile_handle(&author_id))
                    .await
            }
            None => None,
        }
    };
    let photo_set = post.missing_photo_set().map(str::to_owned);
    let photos_fut = missing_photos(state, photo_set.as_deref(), winner);

    let (handle, photos) = tokio::join!(handle_fut, photos_fut);
    if let Some(handle) = handle {
        post.author_handle = Some(handle);
    }
    post.add_photos(photos);
    Ok(post)
}

/// Photos the post page left out of a cut-short grid, fetched as the winning
/// identity. A rate limit or checkpoint there cools the account down like a
/// failed scrape; the post keeps the photos it has either way.
pub async fn missing_photos(
    state: &AppState,
    token: Option<&str>,
    winner: Option<usize>,
) -> Vec<String> {
    let Some(token) = token else {
        return Vec::new();
    };
    let fetch = ACCOUNT_OVERRIDE.scope(winner, photo_set::fetch_photos(&state.ctx, token));
    match fetch.await {
        Ok(photos) => photos,
        Err(e) => {
            debug!(%token, error = %e, "photo set fetch failed");
            if let Some(account) = winner.filter(|_| {
                matches!(
                    e,
                    FacebedError::RateLimited { .. } | FacebedError::Checkpointed
                )
            }) {
                penalize_account(state, account, &e);
            }
            Vec::new()
        }
    }
}

/// Scrape one post without running the optional `profile.php` handle lookup,
/// returning `(post, lookup_author_id, winning_identity)` so callers can run
/// the handle lookup in parallel with the video size probe.
pub(super) async fn scrape_with_accounts_raw(
    state: &AppState,
    path: &str,
    kind: ParserKind,
) -> Result<(ParsedPost, Option<String>, Option<usize>), FacebedError> {
    let key = scope_key(path);
    let order = account_order(&state.ctx.fetcher.cookies().load(), key.as_deref());
    let ((post, lookup_author_id), winner) =
        race_identities(state, path, kind, key, order, |identity| {
            let state = state.clone();
            let path = path.to_owned();
            async move {
                ACCOUNT_OVERRIDE
                    .scope(identity, run_parser(&state, &path, kind))
                    .await
            }
        })
        .await?;
    Ok((post, lookup_author_id, winner))
}

/// Race identities (`Some(account)` or `None` = guest) for one post.
///
/// The first identity in `order` starts at once. The next starts as soon as
/// an attempt fails, or after [`ACCOUNT_HEDGE_AFTER`] without a result, and
/// the first success wins (the rest are aborted). Only healthy accounts are
/// used as a slow-read hedge; with a single account the hedge re-runs it, and
/// that re-read is dropped if it is not done within [`ACCOUNT_HEDGE_AFTER`].
///
/// Guest (no cookies) is the last resort, started only after a failure:
/// public page posts still load when the author blocked our account or the
/// cookie went bad, but photos and groups may be login-walled for guests, so
/// it would be a poor hedge for a slow read.
///
/// The first attempt whose connection drops is sent again as the same identity
/// (see [`is_dropped_connection`]), at most once per post.
///
/// Accounts are only penalized on account-level errors: checkpoint, rate
/// limit, login wall. Losing a race is not evidence: private groups fail
/// everywhere, slow-drips are transient, and "not a member of this group" is
/// per-scope, which affinity (set for the winner) already handles.
///
/// When every identity answered and none could see the post, that verdict is
/// kept for [`crate::embed_cache::FAILURE_TTL`] so pasting the link again does
/// not repeat the race. Anything a retry could fix is not kept: blocked
/// accounts, network and parser errors, reads slow enough to have been cut,
/// identities there was no time to try.
async fn race_identities<T, F, Fut>(
    state: &AppState,
    path: &str,
    kind: ParserKind,
    key: Option<String>,
    order: Vec<Option<usize>>,
    attempt: F,
) -> Result<(T, Option<usize>), FacebedError>
where
    T: Send + 'static,
    F: Fn(Option<usize>) -> Fut,
    Fut: std::future::Future<Output = Result<T, FacebedError>> + Send + 'static,
{
    use tokio::time::Instant as TokioInstant;
    let cache_path = url_clean::cache_path(path);
    if let Ok(mut cache) = state.embed_cache.lock() {
        if let Some(reason) = cache.get_failure(&cache_path, Instant::now()) {
            debug!(path = %path, "reusing recent no-data result");
            return Err(FacebedError::NoData(reason));
        }
    }
    let deadline = crate::fetch::RESPONSE_DEADLINE
        .try_with(|deadline| *deadline)
        .unwrap_or_else(|_| Instant::now() + DISCORD_RESPONSE_BUDGET);
    let last_start = TokioInstant::from_std(deadline) - ATTEMPT_MIN_REMAINING;
    let race_started = TokioInstant::now();
    let label = |identity: Option<usize>| match identity {
        Some(i) => state
            .ctx
            .fetcher
            .cookies()
            .load()
            .label_at(i)
            .unwrap_or("")
            .to_owned(),
        None => String::from("guest"),
    };

    let mut queue: std::collections::VecDeque<Option<usize>> = order.into();
    let first = queue.pop_front().flatten();
    let mut solo_hedge = queue.is_empty();
    let mut guest_fallback = first.is_some();
    let mut tasks = tokio::task::JoinSet::new();
    // `reread`: the identity already has an attempt running. A re-read only
    // helps if it is fast; one still running after ACCOUNT_HEDGE_AFTER is
    // slow-dripped too and can never overtake the original, so it is dropped
    // (`None`) instead of holding the response until it is cut. Any hedge
    // (`hedge_limit`) is also dropped when page reads run over their budget.
    let spawn = |tasks: &mut tokio::task::JoinSet<_>,
                 identity: Option<usize>,
                 hedge_limit: Option<Duration>| {
        let fut = attempt(identity);
        let fetcher = state.ctx.fetcher.clone();
        tasks.spawn(crate::fetch::RESPONSE_DEADLINE.scope(deadline, async move {
            let started = TokioInstant::now();
            let result = match hedge_limit {
                None => Some(fut.await),
                Some(limit) => tokio::select! {
                    biased;
                    result = fut => Some(result),
                    _ = tokio::time::sleep(limit) => None,
                    _ = fetcher.page_budget_exceeded() => None,
                },
            };
            (identity, started.elapsed(), result)
        }));
    };
    spawn(&mut tasks, first, None);
    let mut hedge_at = race_started + ACCOUNT_HEDGE_AFTER;
    let mut failed: Option<(Option<usize>, FacebedError)> = None;
    let mut penalized = PENALIZED_ACCOUNTS.try_with(Vec::clone).unwrap_or_default();
    let mut unseen_by_all = true;
    let mut resent = false;

    loop {
        let cooled = |i: usize| state.ctx.fetcher.cookies().load().in_cooldown(i);
        let hedge = match queue.front() {
            Some(Some(i)) if cooled(*i) => None,
            Some(next) => Some((*next, false)),
            // Re-read the only identity only if it is a healthy account.
            None if solo_hedge => first.filter(|i| !cooled(*i)).map(|i| (Some(i), true)),
            None => None,
        }
        .filter(|_| hedge_at <= last_start);
        tokio::select! {
            joined = tasks.join_next() => {
                let Some(joined) = joined else { break };
                let Ok((identity, elapsed, result)) = joined else {
                    warn!(path = %path, "scrape attempt aborted");
                    unseen_by_all = false;
                    continue;
                };
                let Some(result) = result else {
                    info!(
                        path = %path,
                        account = %label(identity),
                        race_ms = race_started.elapsed().as_millis(),
                        "dropping hedge"
                    );
                    // Dropped for memory before it was tried: keep it as a failover.
                    if identity != first {
                        if tasks.is_empty() {
                            spawn(&mut tasks, identity, None);
                        } else {
                            queue.push_front(identity);
                        }
                    }
                    continue;
                };
                match result {
                    Ok(post) => {
                        if let Some(winner) = identity {
                            let jar = state.ctx.fetcher.cookies().load();
                            jar.mark_ok(winner);
                            if let Some(k) = key {
                                jar.set_affinity(k, winner);
                            }
                        }
                        debug!(
                            path = %path,
                            kind = ?kind,
                            account = %label(identity),
                            scrape_ms = elapsed.as_millis(),
                            race_ms = race_started.elapsed().as_millis(),
                            "post scraped"
                        );
                        return Ok((post, identity));
                    }
                    Err(e) => {
                        warn!(
                            path = %path,
                            kind = ?kind,
                            account = %label(identity),
                            error = %e,
                            attempt_ms = elapsed.as_millis(),
                            race_ms = race_started.elapsed().as_millis(),
                            "scrape attempt failed"
                        );
                        if let Some(account) = identity {
                            if is_account_level(&e) && !penalized.contains(&account) {
                                penalized.push(account);
                                penalize_account(state, account, &e);
                            }
                        }
                        unseen_by_all &= match &e {
                            FacebedError::NoData(_) => elapsed < PARTIAL_STREAM_DEADLINE,
                            FacebedError::LoginWall(_) => identity.is_none(),
                            _ => false,
                        };
                        solo_hedge = false;
                        let resend = !resent && is_dropped_connection(&e);
                        if !resend && !is_retryable(&e) {
                            queue.clear();
                            guest_fallback = false;
                        }
                        failed = Some(error_to_report(failed.take(), (identity, e)));
                        let next = if resend {
                            resent = true;
                            Some(identity)
                        } else {
                            queue.pop_front().or_else(|| {
                                std::mem::take(&mut guest_fallback).then_some(None)
                            })
                        };
                        if let Some(next) = next {
                            if TokioInstant::now() <= last_start {
                                spawn(&mut tasks, next, None);
                                hedge_at = TokioInstant::now() + ACCOUNT_HEDGE_AFTER;
                            } else {
                                unseen_by_all = false;
                            }
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(hedge_at), if hedge.is_some() => {
                let Some((next, reread)) = hedge else { continue };
                if !reread {
                    queue.pop_front();
                }
                solo_hedge = false;
                info!(
                    path = %path,
                    account = %label(next),
                    race_ms = race_started.elapsed().as_millis(),
                    "slow scrape; hedging with another attempt"
                );
                let limit = if reread { ACCOUNT_HEDGE_AFTER } else { DISCORD_RESPONSE_BUDGET };
                spawn(&mut tasks, next, Some(limit));
                hedge_at = TokioInstant::now() + ACCOUNT_HEDGE_AFTER;
            }
        }
    }

    let err = failed.map_or_else(
        || FacebedError::no_data("no accounts available"),
        |(_, e)| e,
    );
    warn!(
        path = %path,
        kind = ?kind,
        error = %err,
        race_ms = race_started.elapsed().as_millis(),
        "embed render failed"
    );
    if let (true, FacebedError::NoData(reason)) = (unseen_by_all, &err) {
        if let Ok(mut cache) = state.embed_cache.lock() {
            cache.insert_failure(cache_path, reason.clone(), Instant::now());
        }
    }
    Err(err)
}

/// Pick which of two failed attempts to report: a cookie account's parser bug
/// first (so the webhook sees it), then a cookie account's error, then guest's,
/// whose login wall is expected noise. A tie goes to the later one. The other is
/// dropped at once, because a parser error holds its whole page.
fn error_to_report(
    kept: Option<(Option<usize>, FacebedError)>,
    new: (Option<usize>, FacebedError),
) -> (Option<usize>, FacebedError) {
    let rank = |(identity, e): &(Option<usize>, FacebedError)| match e {
        _ if identity.is_none() => 0,
        FacebedError::Parse { .. } => 2,
        _ => 1,
    };
    match kept {
        Some(kept) if rank(&kept) > rank(&new) => kept,
        _ => new,
    }
}

/// Healthy accounts in configured priority, the account that last worked for
/// this group/profile hoisted to the front, then cooled-down accounts as a
/// last resort. An empty jar yields `[None]` (one guest attempt).
fn account_order(jar: &crate::cookies::CookieJar, key: Option<&str>) -> Vec<Option<usize>> {
    if jar.is_empty() {
        return vec![None];
    }
    let mut order = jar.priority_order();
    if let Some(pref) = key.and_then(|k| jar.affinity_for(k)) {
        if let Some(pos) = order.iter().position(|&i| i == pref && !jar.in_cooldown(i)) {
            let pref = order.remove(pos);
            order.insert(0, pref);
        }
    }
    order.into_iter().map(Some).collect()
}

fn is_retryable(e: &FacebedError) -> bool {
    match e {
        FacebedError::NoData(_)
        | FacebedError::LoginWall(_)
        | FacebedError::Parse { .. }
        | FacebedError::RateLimited { .. }
        | FacebedError::Checkpointed => true,
        FacebedError::Http(err) => err.is_timeout() || err.is_connect() || err.is_decode(),
    }
}

/// An established connection died before or during the response. That says
/// nothing about the post or the identity, so the same request is sent once
/// more, on a new connection. Failing to connect at all is not included: the
/// connect timeout alone would use up the rest of the budget.
fn is_dropped_connection(e: &FacebedError) -> bool {
    match e {
        FacebedError::Http(err) => {
            !err.is_connect() && (err.is_request() || err.is_body() || err.is_decode())
        }
        _ => false,
    }
}

/// Checkpoints, rate limits and login walls implicate the cookie itself.
/// Everything else only counts when another account succeeded instead.
fn is_account_level(e: &FacebedError) -> bool {
    matches!(
        e,
        FacebedError::RateLimited { .. } | FacebedError::Checkpointed | FacebedError::LoginWall(_)
    )
}

/// Apply cooldown and alerting appropriate to a failed attempt's cause.
fn penalize_account(state: &AppState, account_index: usize, e: &FacebedError) {
    let jar = state.ctx.fetcher.cookies().load();
    match e {
        FacebedError::RateLimited { retry_after } => {
            jar.mark_rate_limited(account_index, *retry_after);
        }
        FacebedError::Checkpointed => {
            let count = jar.mark_checkpointed(account_index);
            maybe_notify_bad_account(state, &jar, account_index, count, e);
        }
        _ => {
            let count = jar.mark_failed(account_index);
            maybe_notify_bad_account(state, &jar, account_index, count, e);
        }
    }
}

/// Fire a Discord webhook when an account has failed [`NOTIFY_FAILURE_THRESHOLD`]
/// times in a row. Resets the counter afterwards so the next bad streak
/// re-alerts instead of spamming on every subsequent failure.
fn maybe_notify_bad_account(
    state: &AppState,
    jar: &crate::cookies::CookieJar,
    account_index: usize,
    count: u64,
    e: &FacebedError,
) {
    if count != NOTIFY_FAILURE_THRESHOLD {
        return;
    }
    let label = jar.label_at(account_index).unwrap_or("?");
    let msg = format!(
        "@everyone account `{label}` failed {count}× in a row — cookie likely expired or checkpointed. \
         Please re-export and update `cookies-{label}.json`. Last error: `{e}`"
    );
    warn!(account = %label, count, "notifying admin about bad account");
    state.notifier.warn(msg, None);
    jar.reset_failure_count(account_index);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::test_support::{activity_post, test_state};

    use std::sync::Arc;

    /// A fake Facebook where account `i` gets `answers[i]` for a share link and
    /// guest gets the last one. A `Location` is answered as a redirect, an
    /// address starting with `=` as a page naming it as canonical (HEAD on such
    /// a page tells nothing). Returns the state, the link, and who asked how.
    async fn fake_share(
        answers: &'static [&'static str],
    ) -> (AppState, String, Arc<std::sync::Mutex<Vec<String>>>) {
        use axum::response::IntoResponse;

        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        let guest = answers.len() - 1;
        let server = axum::Router::new().fallback(
            move |method: axum::http::Method, headers: axum::http::HeaderMap| async move {
                let account = headers
                    .get("cookie")
                    .and_then(|cookie| cookie.to_str().ok()?.strip_prefix("c_user=")?.parse().ok());
                let who = account.map_or("guest".into(), |i: usize| i.to_string());
                log.lock().unwrap().push(format!("{method} {who}"));
                let answer = answers[account.unwrap_or(guest)];
                match answer.strip_prefix('=') {
                    Some(canonical) => axum::response::Html(format!(
                        "<link rel=\"canonical\" href=\"{canonical}\"/></head>"
                    ))
                    .into_response(),
                    None => axum::response::Redirect::to(answer).into_response(),
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, server).await });

        let accounts: Vec<_> = (0..guest)
            .map(|i| {
                let entry = serde_json::json!({"name": "c_user", "value": i.to_string()});
                serde_json::json!({"label": format!("a{i}"), "entries": [entry]})
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        let cookies = serde_json::json!({ "accounts": accounts }).to_string();
        std::fs::write(&path, cookies).unwrap();
        let jar = crate::cookies::CookieJar::load(&path).unwrap();
        let mut state = test_state();
        state.ctx = Arc::new(crate::parsers::ParserCtx {
            fetcher: Arc::new(crate::fetch::Fetcher::with_fake_facebook(jar, addr)),
            config: state.ctx.config.clone(),
        });
        let link = format!("http://www.facebook.com:{}/share/p/A/", addr.port());
        (state, link, asked)
    }

    const POST: &str = "/page/posts/1";
    const LOGIN: &str = "/login/?next=x";
    const CHECKPOINT: &str = "/checkpoint/1/?next=x";

    #[tokio::test]
    async fn blocked_account_hands_the_share_link_to_the_next_one_and_cools_down() {
        let cases: [(&'static [&'static str], &[&str], &[usize]); 5] = [
            (&[POST, POST, LOGIN], &["HEAD 0"], &[]),
            (&[LOGIN, POST, LOGIN], &["HEAD 0", "HEAD 1"], &[0]),
            (
                &["=/login/", "/recover/initiate", POST, LOGIN],
                &["HEAD 0", "GET 0", "HEAD 1", "HEAD 2"],
                &[0, 1],
            ),
            (
                &[LOGIN, CHECKPOINT, POST],
                &["HEAD 0", "HEAD 1", "HEAD guest"],
                &[0, 1],
            ),
            // Finding nothing is no evidence against the account.
            (
                &["=/share/p/A/", POST],
                &["HEAD 0", "GET 0", "HEAD guest"],
                &[],
            ),
        ];
        for (answers, requests, blocked) in cases {
            let (state, link, asked) = fake_share(answers).await;
            let (resolved, penalized) = super::resolve_share(&state, &link).await.unwrap();
            assert_eq!(resolved.as_deref(), Some("page/posts/1"), "{answers:?}");
            assert_eq!(*asked.lock().unwrap(), requests, "{answers:?}");
            assert_eq!(penalized, blocked, "{answers:?}");
            let jar = state.ctx.fetcher.cookies().load();
            let cooled: Vec<_> = (0..jar.len()).filter(|&i| jar.in_cooldown(i)).collect();
            assert_eq!(cooled, blocked, "{answers:?}");
        }
    }

    #[tokio::test]
    async fn guest_is_not_asked_about_a_link_into_a_private_group() {
        let (state, link, asked) = fake_share(&["=/groups/1/", POST]).await;
        let (resolved, penalized) = super::resolve_share(&state, &link).await.unwrap();
        assert_eq!((resolved, penalized), (None, Vec::new()));
        assert_eq!(*asked.lock().unwrap(), ["HEAD 0", "GET 0"]);
    }

    #[tokio::test]
    async fn share_link_nobody_can_open_resolves_to_nothing_and_alerts() {
        let (state, link, asked) = fake_share(&[LOGIN, LOGIN]).await;
        let jar = state.ctx.fetcher.cookies().load_full();
        for _ in 0..NOTIFY_FAILURE_THRESHOLD {
            let (resolved, _) = super::resolve_share(&state, &link).await.unwrap();
            assert_eq!(resolved, None);
        }
        assert_eq!(asked.lock().unwrap()[..2], ["HEAD 0", "HEAD guest"]);
        // The alert fired: it is what resets the count.
        assert_eq!(jar.mark_failed(0), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn block_counted_by_the_share_lookup_is_not_counted_again_by_the_scrape() {
        for (already, count) in [(vec![0], 1), (vec![], 2)] {
            let (state, ..) = fake_share(&[LOGIN, LOGIN]).await;
            let jar = state.ctx.fetcher.cookies().load_full();
            let attempt =
                |_| async { Err::<ParsedPost, _>(FacebedError::LoginWall("cookie".into())) };
            let order = vec![Some(0)];
            let race =
                super::race_identities(&state, "p", ParserKind::JsonPost, None, order, attempt);
            assert!(PENALIZED_ACCOUNTS.scope(already, race).await.is_err());
            assert_eq!(jar.mark_failed(0), count);
        }
    }

    fn one_account_state() -> AppState {
        let state = test_state();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        std::fs::write(&path, r#"[{"name":"c_user","value":"1"}]"#).unwrap();
        let jar = crate::cookies::CookieJar::load(&path).unwrap();
        state.ctx.fetcher.cookies().store(Arc::new(jar));
        state
    }

    /// One account: its first read is cut at 4.8s, the 3s re-read takes
    /// `reread_ms` and succeeds, guest (started on the failure) hits a login
    /// wall. Returns the outcome, the race duration, and the attempt count.
    async fn race_one_slow_account(
        reread_ms: u64,
    ) -> (
        Result<(ParsedPost, Option<usize>), FacebedError>,
        std::time::Duration,
        usize,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let state = one_account_state();
        let calls = Arc::new(AtomicUsize::new(0));
        let attempt = |identity: Option<usize>| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                let (delay, result) = match (identity, call) {
                    (Some(0), 0) => (4800, Err(FacebedError::no_data("cut"))),
                    (Some(0), _) => (reread_ms, Ok(activity_post())),
                    (None, _) => (700, Err(FacebedError::LoginWall("guest".into()))),
                    _ => unreachable!(),
                };
                tokio::time::sleep(Duration::from_millis(delay)).await;
                result
            }
        };
        let started = tokio::time::Instant::now();
        let result = super::race_identities(
            &state,
            "groups/1/posts/2/",
            ParserKind::JsonPost,
            None,
            vec![Some(0)],
            attempt,
        )
        .await;
        assert!(!state.ctx.fetcher.cookies().load().in_cooldown(0));
        (result, started.elapsed(), calls.load(Ordering::SeqCst))
    }

    #[tokio::test(start_paused = true)]
    async fn fast_reread_wins_after_the_first_read_and_guest_fail() {
        let (result, elapsed, calls) = race_one_slow_account(2700).await;
        assert!(result.is_ok());
        assert_eq!(elapsed.as_millis(), 5700);
        assert_eq!(calls, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_reread_is_dropped_instead_of_holding_the_response() {
        // The re-read would finish at 7s; it is dropped 3s after it started.
        let (result, elapsed, _) = race_one_slow_account(4000).await;
        assert!(matches!(result, Err(FacebedError::NoData(_))));
        assert_eq!(elapsed.as_millis(), 6000);
    }

    /// Every attempt fails after 5s; returns the identities tried in order.
    async fn identities_tried(state: &AppState, order: Vec<Option<usize>>) -> Vec<Option<usize>> {
        let tried = Arc::new(std::sync::Mutex::new(Vec::new()));
        let attempt = |identity: Option<usize>| {
            tried.lock().unwrap().push(identity);
            async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Err::<ParsedPost, _>(FacebedError::no_data("slow"))
            }
        };
        let path = "groups/1/posts/2/";
        let _ =
            super::race_identities(state, path, ParserKind::JsonPost, None, order, attempt).await;
        let tried = tried.lock().unwrap().clone();
        tried
    }

    #[tokio::test(start_paused = true)]
    async fn guest_is_never_reread() {
        assert_eq!(
            identities_tried(&test_state(), vec![None]).await,
            vec![None]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cooled_account_is_never_reread() {
        let state = one_account_state();
        state.ctx.fetcher.cookies().load().mark_failed(0);
        assert_eq!(
            identities_tried(&state, vec![Some(0)]).await,
            vec![Some(0), None]
        );
    }

    /// Two accounts; the first fails at `fail_ms` and page reads go over budget
    /// at 4s, with the hedge (started at 3s) running. Returns the identities tried.
    async fn hedge_over_page_budget(fail_ms: u64) -> Vec<Option<usize>> {
        let state = test_state();
        let tried = std::sync::Mutex::new(Vec::new());
        let attempt = |identity| {
            tried.lock().unwrap().push(identity);
            async move {
                let (ms, result) = match identity {
                    Some(0) => (fail_ms, Err(FacebedError::no_data("private"))),
                    Some(_) => (1500, Ok(activity_post())),
                    None => (300, Err(FacebedError::LoginWall("guest".into()))),
                };
                tokio::time::sleep(Duration::from_millis(ms)).await;
                result
            }
        };
        let order = vec![Some(0), Some(1)];
        let race = super::race_identities(&state, "x", ParserKind::Comment, None, order, attempt);
        let fill = async {
            tokio::time::sleep(Duration::from_secs(4)).await;
            let over = crate::fetch::HEDGE_PAGE_BUDGET + 1;
            let held = &state.ctx.fetcher.page_bytes_in_flight;
            held.fetch_add(over, std::sync::atomic::Ordering::SeqCst);
        };
        assert_eq!(tokio::join!(race, fill).0.unwrap().1, Some(1));
        tried.into_inner().unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn hedge_dropped_over_page_budget_stays_a_failover() {
        let tried = [Some(0), Some(1), Some(1)];
        assert_eq!(hedge_over_page_budget(5000).await, tried);
    }

    #[tokio::test(start_paused = true)]
    async fn hedge_dropped_after_every_other_attempt_failed_restarts() {
        let tried = [Some(0), Some(1), None, Some(1)];
        assert_eq!(hedge_over_page_budget(3500).await, tried);
    }

    /// Races `order` with every identity failing after `delay_ms`,
    /// twice, the second time with a trailing slash; returns how many attempts
    /// the repeat made and both errors.
    async fn attempts_on_repeat(
        delay_ms: u64,
        order: &[Option<usize>],
        failure: impl Fn(Option<usize>) -> FacebedError,
    ) -> (usize, [FacebedError; 2]) {
        let state = test_state();
        let calls = std::cell::Cell::new(0);
        let race = |path: &'static str| {
            let attempt = |identity| {
                calls.set(calls.get() + 1);
                let error = failure(identity);
                async move {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    Err::<ParsedPost, _>(error)
                }
            };
            let order = order.to_vec();
            // The paused clock runs ahead of the real one the default uses.
            let deadline = tokio::time::Instant::now().into_std() + DISCORD_RESPONSE_BUDGET;
            crate::fetch::RESPONSE_DEADLINE.scope(
                deadline,
                super::race_identities(&state, path, ParserKind::JsonPost, None, order, attempt),
            )
        };
        let first = race("page/posts/1").await.unwrap_err();
        let before = calls.replace(0);
        assert!(before > 0);
        let second = race("page/posts/1/").await.unwrap_err();
        (calls.get(), [first, second])
    }

    #[tokio::test(start_paused = true)]
    async fn post_unseen_by_every_identity_is_not_raced_again() {
        let (repeat, errors) =
            attempts_on_repeat(700, &[Some(0), Some(1)], |identity| match identity {
                Some(_) => FacebedError::no_data("private"),
                None => FacebedError::LoginWall("guest".into()),
            })
            .await;
        assert_eq!(repeat, 0);
        assert_eq!(errors[0].to_string(), errors[1].to_string());
    }

    #[tokio::test(start_paused = true)]
    async fn failures_a_retry_could_fix_are_raced_again() {
        let accounts = [Some(0), Some(1)];
        // The other account and guest have no data, so the reported error is
        // often NoData even though account 0 never got to look.
        let blocked: [fn() -> FacebedError; 4] = [
            || FacebedError::rate_limited(None),
            FacebedError::checkpointed,
            || FacebedError::LoginWall("cookie".into()),
            || FacebedError::parse("bug"),
        ];
        for blocked in blocked {
            let (repeat, _) = attempts_on_repeat(700, &accounts, |identity| match identity {
                Some(0) => blocked(),
                _ => FacebedError::no_data("private"),
            })
            .await;
            assert_eq!(repeat, 3, "{}", blocked());
        }
        // Guest-only: nothing but the wall, which may be about our address.
        let wall = |_| FacebedError::LoginWall("guest".into());
        assert_eq!(attempts_on_repeat(700, &[None], wall).await.0, 1);
        let no_data = |_| FacebedError::no_data("empty");
        // Slow enough to be a cut read.
        assert_eq!(attempts_on_repeat(4600, &[None], no_data).await.0, 1);
        // Out of time after three 2s attempts: account 3 and guest never ran.
        let many = [Some(0), Some(1), Some(2), Some(3)];
        assert_eq!(attempts_on_repeat(2000, &many, no_data).await.0, 3);
    }

    /// The error of a request whose server sends `response` and hangs up.
    async fn dropped_after(response: &'static str) -> FacebedError {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert_ne!(socket.read(&mut [0; 1024]).await.unwrap(), 0);
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let read = async { reqwest::get(url).await?.text().await };
        read.await.unwrap_err().into()
    }

    async fn dropped_before_headers() -> FacebedError {
        dropped_after("").await
    }

    async fn dropped_mid_body() -> FacebedError {
        dropped_after("HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\npart").await
    }

    /// Attempts fail with `errors` in turn, each after `delay_ms`, then
    /// succeed. Returns the identities tried and the outcome.
    async fn race_failing_with(
        state: &AppState,
        order: Vec<Option<usize>>,
        delay_ms: u64,
        errors: Vec<FacebedError>,
    ) -> (
        Vec<Option<usize>>,
        Result<(ParsedPost, Option<usize>), FacebedError>,
    ) {
        tokio::time::pause();
        let tried = std::sync::Mutex::new(Vec::new());
        let errors = std::sync::Mutex::new(errors.into_iter());
        let attempt = |identity: Option<usize>| {
            tried.lock().unwrap().push(identity);
            let error = errors.lock().unwrap().next();
            async move {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                error.map_or_else(|| Ok(activity_post()), Err)
            }
        };
        let path = "groups/1/posts/2/";
        let result =
            super::race_identities(state, path, ParserKind::JsonPost, None, order, attempt).await;
        tokio::time::resume();
        (tried.into_inner().unwrap(), result)
    }

    #[tokio::test]
    async fn dropped_connection_is_resent_as_the_same_identity() {
        for error in [dropped_before_headers().await, dropped_mid_body().await] {
            let state = one_account_state();
            let (tried, result) = race_failing_with(&state, vec![Some(0)], 400, vec![error]).await;
            assert_eq!(tried, vec![Some(0), Some(0)]);
            assert_eq!(result.unwrap().1, Some(0));
            assert!(!state.ctx.fetcher.cookies().load().in_cooldown(0));
        }
    }

    #[tokio::test]
    async fn dropped_connection_is_resent_only_once() {
        let errors = vec![dropped_before_headers().await, dropped_mid_body().await];
        let (tried, result) = race_failing_with(&test_state(), vec![None], 400, errors).await;
        assert_eq!(tried, vec![None, None]);
        assert!(matches!(result, Err(FacebedError::Http(_))));

        let state = one_account_state();
        let errors = vec![dropped_mid_body().await, dropped_mid_body().await];
        let (tried, _) = race_failing_with(&state, vec![Some(0)], 400, errors).await;
        assert_eq!(tried, vec![Some(0), Some(0), None]);
        assert!(!state.ctx.fetcher.cookies().load().in_cooldown(0));
    }

    #[tokio::test]
    async fn dropped_connection_is_not_resent_without_time_left() {
        let errors = vec![dropped_mid_body().await];
        let (tried, _) = race_failing_with(&test_state(), vec![None], 5600, errors).await;
        assert_eq!(tried, vec![None]);
    }

    #[tokio::test]
    async fn refused_connections_and_http_statuses_are_not_resent() {
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let refused = reqwest::get(url).await.unwrap_err();
        let mut response = axum::http::Response::new("");
        *response.status_mut() = axum::http::StatusCode::BAD_GATEWAY;
        let status = reqwest::Response::from(response).error_for_status();
        for error in [refused, status.unwrap_err()] {
            let errors = vec![error.into()];
            let (tried, _) = race_failing_with(&test_state(), vec![None], 400, errors).await;
            assert_eq!(tried, vec![None]);
        }
    }

    #[test]
    fn cookie_parse_bug_is_reported_over_later_failures() {
        let private = || (Some(1), FacebedError::no_data("private"));
        let guest = || (None, FacebedError::LoginWall("guest".into()));
        let report = |first, second| super::error_to_report(Some(first), second).1;
        for later in [private(), guest()] {
            let err = report((Some(0), FacebedError::parse("bug")), later);
            assert!(matches!(err, FacebedError::Parse { .. }));
        }
        assert!(matches!(
            report(private(), guest()),
            FacebedError::NoData(_)
        ));
        assert!(matches!(
            report(guest(), private()),
            FacebedError::NoData(_)
        ));
    }

    #[test]
    fn account_order_prefers_affinity_and_defers_cooled_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        std::fs::write(
            &path,
            r#"{"accounts":[{"label":"a","entries":[]},{"label":"b","entries":[]},{"label":"c","entries":[]}]}"#,
        )
        .unwrap();
        let jar = crate::cookies::CookieJar::load(&path).unwrap();
        assert_eq!(super::account_order(&jar, None), [0, 1, 2].map(Some));
        jar.mark_failed(0);
        jar.set_affinity("groups/1".into(), 2);
        assert_eq!(
            super::account_order(&jar, Some("groups/1")),
            [2, 1, 0].map(Some)
        );
        assert_eq!(super::account_order(&jar, None), [1, 2, 0].map(Some));
        assert_eq!(
            super::account_order(&crate::cookies::CookieJar::empty(), None),
            [None]
        );
    }

    #[test]
    fn rate_limit_and_checkpoint_are_retryable() {
        use crate::error::FacebedError;

        assert!(super::is_retryable(&FacebedError::rate_limited(Some(30))));
        assert!(super::is_retryable(&FacebedError::checkpointed()));
    }
}
