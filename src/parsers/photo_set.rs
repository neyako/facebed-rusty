use crate::error::FacebedResult;
use crate::fetch::{EarlyFetch, RESPONSE_DEADLINE};
use crate::jq;
use crate::parsers::util::{contains_bytes, val_str_at, JsonBlockScanner};
use crate::parsers::ParserCtx;
use serde_json::Value;
use std::time::{Duration, Instant};
use url::Url;

const PHOTO_SET_BUDGET: Duration = Duration::from_millis(2000);
const PHOTO_SET_MIN_BUDGET: Duration = Duration::from_millis(1000);

/// Photos of a media set, in post order. The list sits about 30% into a
/// ~3 MB page, so the read stops once its block has streamed. Under a second
/// of budget, a timeout, or a page without the list yields no photos; fetch
/// errors are returned so the caller can cool the account down.
pub async fn fetch_photos(ctx: &ParserCtx, token: &str) -> FacebedResult<Vec<String>> {
    let Some(url) = set_url(token) else {
        return Ok(Vec::new());
    };
    let budget = RESPONSE_DEADLINE
        .try_with(|deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .saturating_sub(Duration::from_millis(100))
        })
        .unwrap_or(PHOTO_SET_BUDGET)
        .min(PHOTO_SET_BUDGET);
    if budget < PHOTO_SET_MIN_BUDGET {
        return Ok(Vec::new());
    }

    let mut scanner = JsonBlockScanner::default();
    let fetch = ctx
        .fetcher
        .fetch_until_with(&url, None, |bytes| photos_in_prefix(&mut scanner, bytes));
    match tokio::time::timeout(budget, fetch).await {
        Ok(Ok(EarlyFetch::Early(photos))) => Ok(photos),
        Ok(Ok(EarlyFetch::Full(_))) => Ok(Vec::new()),
        Ok(Err(e)) => Err(e),
        Err(_elapsed) => {
            tracing::debug!(%token, budget_ms = budget.as_millis(), "photo set fetch timed out");
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
pub fn parse_html(html: &[u8]) -> Vec<String> {
    photos_in_prefix(&mut JsonBlockScanner::default(), html).unwrap_or_default()
}

fn set_url(token: &str) -> Option<String> {
    let valid = !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return None;
    }
    let mut url = Url::parse("https://www.facebook.com/media/set/").ok()?;
    url.query_pairs_mut()
        .append_pair("set", token)
        .append_pair("type", "3");
    Some(url.into())
}

fn photos_in_prefix(scanner: &mut JsonBlockScanner, html: &[u8]) -> Option<Vec<String>> {
    let mut photos = None;
    scanner.scan_completed_blocks(html, |block| {
        photos = photos_in_block(block);
        photos.is_some()
    });
    photos
}

fn photos_in_block(block: &[u8]) -> Option<Vec<String>> {
    if !contains_bytes(block, b"__isMediaSet") {
        return None;
    }
    let root: Value = serde_json::from_slice(block).ok()?;
    let edges = jq::all(&root, "album")
        .into_iter()
        .filter(|album| album.get("__isMediaSet").is_some())
        .find_map(|album| album.pointer("/media/edges")?.as_array())?;
    let photos = edges
        .iter()
        .filter_map(|edge| edge.get("node"))
        .filter(|node| node.get("is_playable").and_then(Value::as_bool) != Some(true))
        .filter_map(|node| node.get("image").and_then(|image| val_str_at(image, "uri")))
        .filter(|uri| !uri.is_empty())
        .map(str::to_owned)
        .collect();
    Some(photos)
}
