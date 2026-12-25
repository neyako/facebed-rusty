//! Mastodon-style Activity endpoints Discord reads after discovering
//! `<link rel="alternate" type="application/activity+json">`.

use super::dispatch::{is_share_path, ParserKind};
use super::race::{resolve_share, scrape_with_accounts};
use super::{
    json_response, json_status_response, request_origin, AppState, DISCORD_RESPONSE_BUDGET,
};
use crate::error::FacebedError;
use crate::fetch::PENALIZED_ACCOUNTS;
use crate::parsers::ParsedPost;
use crate::url_clean;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use std::time::Instant;
use tracing::{debug, warn};

fn activity_error_response(status: StatusCode) -> Response {
    let mut response = json_status_response(
        status,
        serde_json::json!({
            "error": status.canonical_reason().unwrap_or("error"),
        })
        .to_string(),
    );
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            HeaderValue::from_static("2"),
        );
    }
    response
}

pub(super) async fn activity_status(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    activity_status_for_id(state, id, request_origin(&headers).unwrap_or_default()).await
}

pub(super) async fn user_activity_status(
    State(state): State<AppState>,
    axum::extract::Path((_username, id)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    activity_status_for_id(state, id, request_origin(&headers).unwrap_or_default()).await
}

async fn activity_status_for_id(state: AppState, id: String, origin: String) -> Response {
    match activity_post_for_id(&state, &id).await {
        Ok(post) => json_response(crate::activity::status_json(&id, &post, &origin)),
        Err(status) => activity_error_response(status),
    }
}

async fn activity_post_for_id(state: &AppState, id: &str) -> Result<ParsedPost, StatusCode> {
    let mut completion = start_activity(state, id)?;
    // watch retains completion even if the scrape finishes before this request
    // begins waiting. Notify::notify_waiters would lose that wakeup.
    if *completion.borrow() == StatusCode::SERVICE_UNAVAILABLE
        && tokio::time::timeout(DISCORD_RESPONSE_BUDGET, completion.changed())
            .await
            .is_err()
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let status = *completion.borrow();
    if status == StatusCode::OK {
        if let Ok(mut cache) = state.embed_cache.lock() {
            if let Some(post) = cache.get_activity(id, Instant::now()) {
                return Ok(post);
            }
        }
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Err(status)
}

/// Coalesced Activity lookup and cold-cache scrape for an Activity status ID.
/// Normal Discord flow hits the `embed_cache.activity` entry populated by
/// `start_embed_scrape`; this also covers cache expiry (including reels whose
/// `shareable_url` is a `/share/r/` link) or direct requests.
fn start_activity(
    state: &AppState,
    id: &str,
) -> Result<tokio::sync::watch::Receiver<StatusCode>, StatusCode> {
    let decoded_path = crate::activity::decode_status_path(id).ok_or(StatusCode::BAD_REQUEST)?;
    let mut pending = state
        .pending_activity
        .lock()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // Check under the pending lock before routing so any cached `post.url`
    // (including a reel's `/share/r/` `shareable_url`) is served directly and
    // a completing scrape cannot slip between lookup and registration.
    if let Ok(mut cache) = state.embed_cache.lock() {
        if cache.get_activity(id, Instant::now()).is_some() {
            let (_, completion) = tokio::sync::watch::channel(StatusCode::OK);
            return Ok(completion);
        }
    }
    if let Some(completion) = pending.get(id) {
        return Ok(completion.clone());
    }
    let direct_target = if is_share_path(&decoded_path) {
        None
    } else {
        Some(route_activity_path(&decoded_path)?)
    };
    let permit = state
        .fetch_limit
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let (finished, completion) = tokio::sync::watch::channel(StatusCode::SERVICE_UNAVAILABLE);
    pending.insert(id.to_owned(), completion.clone());
    let state = state.clone();
    let id = id.to_owned();
    tokio::spawn(async move {
        let _permit = permit;
        let _guard = super::PendingGuard::new(state.pending_activity.clone(), id.clone());
        let started = Instant::now();
        let result = tokio::time::timeout(
            DISCORD_RESPONSE_BUDGET,
            crate::fetch::RESPONSE_DEADLINE.scope(started + DISCORD_RESPONSE_BUDGET, async {
                let (routed_path, kind, resolved_id, penalized) = match direct_target {
                    Some((path, kind)) => (path, kind, None, Vec::new()),
                    None => resolve_share_activity_target(&state, &decoded_path).await?,
                };
                let routed_id =
                    crate::activity::status_id(&url_clean::ensure_absolute(&routed_path));
                if resolved_id.is_some() {
                    if let Ok(mut cache) = state.embed_cache.lock() {
                        let now = Instant::now();
                        if let Some((post, expires_at)) = routed_id
                            .as_deref()
                            .and_then(|rid| cache.get_activity_with_expiry(rid, now))
                            .or_else(|| {
                                resolved_id
                                    .as_deref()
                                    .and_then(|rid| cache.get_activity_with_expiry(rid, now))
                            })
                        {
                            return Ok::<_, FacebedError>((routed_path, post, Some(expires_at)));
                        }
                    }
                }
                let post = PENALIZED_ACCOUNTS
                    .scope(penalized, scrape_with_accounts(&state, &routed_path, kind))
                    .await?;
                Ok::<_, FacebedError>((routed_path, post, None))
            }),
        )
        .await;
        let status = match result {
            Ok(Ok((routed_path, post, cached_expiry))) => {
                if let Ok(mut cache) = state.embed_cache.lock() {
                    let now = Instant::now();
                    match cached_expiry {
                        Some(expires_at) => {
                            cache.insert_activity_until(&id, post, now, expires_at);
                        }
                        None => {
                            if let Some(canonical_id) = crate::activity::status_id(&post.url) {
                                cache.insert_activity(&canonical_id, post.clone(), now);
                            }
                            if let Some(routed_id) = crate::activity::status_id(
                                &url_clean::ensure_absolute(&routed_path),
                            ) {
                                cache.insert_activity(&routed_id, post.clone(), now);
                            }
                            cache.insert_activity(&id, post, now);
                        }
                    }
                }
                StatusCode::OK
            }
            Ok(Err(_)) => StatusCode::NOT_FOUND,
            Err(_) => {
                warn!(path = %decoded_path, budget_ms = DISCORD_RESPONSE_BUDGET.as_millis(), "activity scrape exceeded Discord response budget");
                StatusCode::SERVICE_UNAVAILABLE
            }
        };
        debug!(path = %decoded_path, elapsed_ms = started.elapsed().as_millis(), %status, "activity scrape finished");
        let _ = finished.send(status);
    });
    Ok(completion)
}

async fn resolve_share_activity_target(
    state: &AppState,
    path: &str,
) -> Result<(String, ParserKind, Option<String>, Vec<usize>), FacebedError> {
    let share_path = url_clean::clean_path(path);
    let cached = state
        .embed_cache
        .lock()
        .ok()
        .and_then(|mut cache| cache.get_share(&share_path, Instant::now()));
    let (resolved, penalized) = match cached {
        Some(resolved) => (resolved, Vec::new()),
        None => {
            let (resolved, penalized) = resolve_share(state, path).await?;
            let resolved =
                resolved.ok_or_else(|| FacebedError::no_data("share did not resolve"))?;
            if let Ok(mut cache) = state.embed_cache.lock() {
                cache.insert_share(share_path, resolved.clone(), Instant::now());
            }
            (resolved, penalized)
        }
    };
    let resolved_id = crate::activity::status_id(&url_clean::ensure_absolute(&resolved));
    let cleaned = url_clean::clean_path(&resolved);
    let (routed, kind) = route_activity_path(&cleaned)
        .map_err(|_| FacebedError::no_data("unsupported share target"))?;
    Ok((routed, kind, resolved_id, penalized))
}

fn route_activity_path(path: &str) -> Result<(String, ParserKind), StatusCode> {
    match super::dispatch::route(path) {
        (path, Some(kind)) => Ok((path, kind)),
        (_, None) => Err(StatusCode::NOT_FOUND),
    }
}

#[cfg(test)]
fn activity_path(id: &str) -> Result<(String, ParserKind), StatusCode> {
    let path = crate::activity::decode_status_path(id).ok_or(StatusCode::BAD_REQUEST)?;
    route_activity_path(&path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::router;
    use crate::routes::test_support::{activity_post, test_state};
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Request, StatusCode};

    use std::time::Instant;
    use tower::ServiceExt;
    #[tokio::test]
    async fn activity_scrapes_coalesce_without_queueing() {
        let state = test_state();
        state.fetch_limit.add_permits(1);
        let id = crate::activity::status_id("https://www.facebook.com/groups/example/posts/123")
            .unwrap();
        let first = super::start_activity(&state, &id).expect("cold scrape");
        assert_eq!(state.fetch_limit.available_permits(), 0);
        let second = super::start_activity(&state, &id).expect("shared scrape");
        assert!(first.same_channel(&second));
        assert_eq!(state.pending_activity.lock().unwrap().len(), 1);
        let second_id =
            crate::activity::status_id("https://www.facebook.com/groups/example/posts/456")
                .unwrap();
        assert!(matches!(
            super::start_activity(&state, &second_id),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        ));
        // No await: the spawned fetch has not been polled. The runtime cancels
        // it on test completion, so this exercises admission without Facebook.
    }

    #[tokio::test]
    async fn activity_waits_for_completion_and_retains_early_failures() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;

        let state = test_state();
        let id = crate::activity::status_id("https://www.facebook.com/groups/example/posts/123")
            .unwrap();
        let (finished, completion) = tokio::sync::watch::channel(StatusCode::SERVICE_UNAVAILABLE);
        state
            .pending_activity
            .lock()
            .unwrap()
            .insert(id.clone(), completion);
        let mut response = Box::pin(super::activity_status_for_id(
            state.clone(),
            id.clone(),
            String::new(),
        ));
        assert!(poll_fn(|cx| Poll::Ready(response.as_mut().poll(cx).is_pending())).await);
        let post = activity_post();
        let expected = crate::activity::status_json(&id, &post, "");
        state
            .embed_cache
            .lock()
            .unwrap()
            .insert_activity(&id, post, Instant::now());
        finished.send(StatusCode::OK).unwrap();
        drop(finished);
        let response = tokio::time::timeout(std::time::Duration::from_millis(100), response)
            .await
            .expect("completed scrape must wake Activity hydration");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            expected.as_bytes()
        );

        let failed_id =
            crate::activity::status_id("https://www.facebook.com/groups/example/posts/999")
                .unwrap();
        let (finished, completion) = tokio::sync::watch::channel(StatusCode::SERVICE_UNAVAILABLE);
        finished.send(StatusCode::NOT_FOUND).unwrap();
        drop(finished);
        state
            .pending_activity
            .lock()
            .unwrap()
            .insert(failed_id.clone(), completion);
        let response = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            super::activity_status_for_id(state, failed_id, String::new()),
        )
        .await
        .expect("early completion is retained");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn activity_alias_returns_cached_status_json_when_preloaded() {
        // Given
        let state = test_state();
        let post = activity_post();
        let id = crate::activity::status_id(&post.url).expect("activity status id");
        let expected = crate::activity::status_json(&id, &post, "");
        state
            .embed_cache
            .lock()
            .expect("activity cache")
            .insert_activity(&id, post, Instant::now());
        let request = Request::builder()
            .uri(format!("/users/example.author/statuses/{id}"))
            .body(Body::empty())
            .expect("activity request");

        // When
        let response = router(state)
            .oneshot(request)
            .await
            .expect("route response");

        // Then
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(&header::HeaderValue::from_static(
                "application/json; charset=utf-8"
            ))
        );
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("activity response body");
        assert_eq!(&body[..], expected.as_bytes());
    }

    #[tokio::test]
    async fn activity_alias_keeps_clickable_facebook_post_on_preview_origin() {
        let state = test_state();
        let post = activity_post();
        let id = crate::activity::status_id(&post.url).unwrap();
        state
            .embed_cache
            .lock()
            .unwrap()
            .insert_activity(&id, post.clone(), Instant::now());
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri(format!("/users/example.author/statuses/{id}"))
                    .header(header::HOST, "preview.example")
                    .header("x-forwarded-proto", "https")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["account"]["url"], post.url);
    }

    #[tokio::test]
    async fn activity_alias_returns_cached_video_status_json_when_preloaded() {
        // Given
        let state = test_state();
        let mut post = activity_post();
        post.video_links = vec!["https://video.example/post.mp4".into()];
        post.thumbnail = Some("https://img.example/post.jpg".into());
        let id = crate::activity::status_id(&post.url).expect("activity status id");
        let expected = crate::activity::status_json(&id, &post, "");
        state
            .embed_cache
            .lock()
            .expect("activity cache")
            .insert_activity(&id, post, Instant::now());
        let request = Request::builder()
            .uri(format!("/users/example.author/statuses/{id}"))
            .body(Body::empty())
            .expect("activity request");

        // When
        let response = router(state)
            .oneshot(request)
            .await
            .expect("route response");

        // Then
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("activity response body");
        assert_eq!(&body[..], expected.as_bytes());
    }

    #[test]
    fn activity_service_unavailable_retries_after_two_seconds() {
        let response = activity_error_response(axum::http::StatusCode::SERVICE_UNAVAILABLE);

        assert_eq!(
            response.headers().get(axum::http::header::RETRY_AFTER),
            Some(&axum::http::HeaderValue::from_static("2"))
        );
        assert_eq!(
            response.headers().get(axum::http::header::CONTENT_TYPE),
            Some(&axum::http::HeaderValue::from_static(
                "application/json; charset=utf-8"
            ))
        );
    }

    #[test]
    fn activity_path_rejects_malformed_and_unsupported_ids() {
        assert!(matches!(
            activity_path("12x"),
            Err(axum::http::StatusCode::BAD_REQUEST)
        ));

        let marketplace =
            crate::activity::status_id("https://www.facebook.com/marketplace/item/123").unwrap();
        assert!(matches!(
            activity_path(&marketplace),
            Err(axum::http::StatusCode::NOT_FOUND)
        ));
    }

    #[test]
    fn activity_path_accepts_every_supported_parser_kind() {
        let group = crate::activity::status_id("https://www.facebook.com/groups/example/posts/123")
            .unwrap();
        let photo =
            crate::activity::status_id("https://www.facebook.com/photo.php?fbid=123&id=456")
                .unwrap();
        let photocom =
            crate::activity::status_id("https://www.facebook.com/photo.php?fbid=123&id=456&type=3")
                .unwrap();
        let reel = crate::activity::status_id("https://www.facebook.com/reel/123").unwrap();
        let watch = crate::activity::status_id("https://www.facebook.com/watch?v=123").unwrap();
        let story = crate::activity::status_id("https://www.facebook.com/stories/123/abc").unwrap();
        let comment = crate::activity::status_id(
            "https://www.facebook.com/groups/example/posts/123?comment_id=456",
        )
        .unwrap();

        assert!(matches!(
            activity_path(&group),
            Ok((path, ParserKind::JsonPost)) if path == "groups/example/posts/123"
        ));
        assert!(matches!(
            activity_path(&photo),
            Ok((path, ParserKind::SinglePhoto)) if path == "photo.php?fbid=123&id=456"
        ));
        assert!(matches!(
            activity_path(&photocom),
            Ok((path, ParserKind::Photocom))
                if path == "photo.php?fbid=123&id=456&type=3"
        ));
        assert!(matches!(
            activity_path(&reel),
            Ok((path, ParserKind::Reels)) if path == "reel/123"
        ));
        assert!(matches!(
            activity_path(&watch),
            Ok((path, ParserKind::Watch)) if path == "watch?v=123"
        ));
        assert!(matches!(
            activity_path(&story),
            Ok((path, ParserKind::Stories)) if path == "stories/123/abc"
        ));
        assert!(matches!(
            activity_path(&comment),
            Ok((path, ParserKind::Comment))
                if path == "groups/example/posts/123?comment_id=456"
        ));
    }

    #[test]
    fn activity_path_keeps_query_when_normalizing_two_segment_reel() {
        let id = crate::activity::status_id(
            "https://www.facebook.com/reel/1376968477584004/1013234327723021?x=1",
        )
        .expect("activity id");

        assert!(matches!(
            activity_path(&id),
            Ok((path, ParserKind::Reels)) if path == "reel/1013234327723021?x=1"
        ));
    }

    #[tokio::test]
    async fn activity_serves_cached_shareable_url_and_reuses_canonical_cache_for_share_alias() {
        let state = test_state();
        let mut post = activity_post();
        post.url = "https://www.facebook.com/share/r/123456/".into();
        let id = crate::activity::status_id(&post.url).unwrap();
        let expected = crate::activity::status_json(&id, &post, "");
        let now = Instant::now();
        state
            .embed_cache
            .lock()
            .unwrap()
            .insert_activity(&id, post, now);

        // Warm hit on a reel whose shareable_url is a `/share/r/` link.
        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/statuses/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], expected.as_bytes());

        // Cold share alias resolves to a warm canonical Activity entry without
        // hitting Facebook and without extending the canonical TTL.
        state.fetch_limit.add_permits(1);
        let canonical = "groups/example/posts/123";
        let canonical_id =
            crate::activity::status_id(&crate::url_clean::ensure_absolute(canonical)).unwrap();
        let canonical_post = activity_post();
        let inserted_at = Instant::now();
        let original_expiry = {
            let mut cache = state.embed_cache.lock().unwrap();
            cache.insert_share(
                "share/p/tokenB".into(),
                format!("{canonical}?rdid=tracking123"),
                inserted_at,
            );
            cache.insert_activity(&canonical_id, canonical_post.clone(), inserted_at);
            cache
                .get_activity_with_expiry(&canonical_id, inserted_at)
                .unwrap()
                .1
        };

        let share_id =
            crate::activity::status_id("https://www.facebook.com/share/p/tokenB").unwrap();
        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/statuses/{share_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            &body[..],
            crate::activity::status_json(&share_id, &canonical_post, "").as_bytes()
        );
        let mut cache = state.embed_cache.lock().unwrap();
        let (_, canonical_expiry_after) = cache
            .get_activity_with_expiry(&canonical_id, inserted_at)
            .unwrap();
        let (_, alias_expiry) = cache
            .get_activity_with_expiry(&share_id, inserted_at)
            .unwrap();
        assert_eq!(canonical_expiry_after, original_expiry);
        assert!(alias_expiry <= original_expiry);
    }

    #[test]
    fn activity_path_normalizes_two_segment_reel_before_dispatch() {
        let id = crate::activity::status_id(
            "https://www.facebook.com/reel/1376968477584004/1013234327723021",
        )
        .expect("activity id");

        assert!(matches!(
            activity_path(&id),
            Ok((path, ParserKind::Reels)) if path == "reel/1013234327723021"
        ));
    }
}
