//! 24-hour Facebook stories. URL pattern: `/stories/<author_id>/<media_id>/...`.
//!
//! JSON layout (block usually contains `bucket`):
//! ```text
//! data.bucket
//!   ├─ owner { id, name, short_name }
//!   └─ unified_stories_with_notes.edges[0].node
//!        ├─ creation_time
//!        ├─ story_card_info.permalink_info.uri    (canonical url)
//!        └─ attachments[0].media
//!             ├─ playable_url           (video story)
//!             └─ image.uri              (photo story)
//! ```

use crate::error::{FacebedError, FacebedResult};
use crate::fetch::{get_json_blocks, EarlyFetch, FetchedPage};
use crate::jq;
use crate::parsers::util::{
    author_avatar_in_node, author_handle_in_node, author_id_in_node, contains_bytes, val_str_at,
    JsonBlockScanner,
};
use crate::parsers::{banned_post, ParsedPost, Parser, ParserCtx};
use crate::url_clean::ensure_absolute;
use serde_json::Value;

pub struct StoriesParser;

impl Parser for StoriesParser {
    async fn process(&self, ctx: &ParserCtx, post_path: &str) -> FacebedResult<ParsedPost> {
        let mut early = EarlyStory::new(post_path);
        match ctx
            .fetcher
            .fetch_until_with(post_path, None, |bytes| early.try_complete(ctx, bytes))
            .await?
        {
            EarlyFetch::Early(post) => Ok(post),
            EarlyFetch::Full(page) => parse_page(ctx, post_path, &page),
        }
    }
}

/// Extract `(<author_id>, <media_id>)` from `/stories/<author_id>/<media_id>`.
fn story_ids_from_path(post_path: &str) -> Option<(&str, &str)> {
    let path = post_path
        .split_once('?')
        .map_or(post_path, |(p, _)| p)
        .trim_start_matches('/');
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    if segments.next()? != "stories" {
        return None;
    }
    let author_id = segments.next()?;
    let media_id = segments.next()?;
    if author_id.is_empty() || !author_id.chars().all(|c| c.is_ascii_digit()) || media_id.is_empty()
    {
        return None;
    }
    Some((author_id, media_id))
}

/// Zero-refetch early stop for `/stories/<author_id>/<media_id>` pages.
/// Only stops early when the parsed bucket belongs to `<author_id>` AND the
/// story node matches `<media_id>` (by node id or permalink), so a tray bucket
/// — even another active story from the same author — can never shadow the
/// requested story.
struct EarlyStory<'a> {
    post_path: &'a str,
    expected_ids: Option<(&'a str, &'a str)>,
    scanner: JsonBlockScanner,
    tries_left: u8,
}

impl<'a> EarlyStory<'a> {
    const MAX_TRIES: u8 = 4;

    fn new(post_path: &'a str) -> Self {
        Self {
            post_path,
            expected_ids: story_ids_from_path(post_path),
            scanner: JsonBlockScanner::default(),
            tries_left: Self::MAX_TRIES,
        }
    }

    fn try_complete(&mut self, ctx: &ParserCtx, prefix: &[u8]) -> Option<ParsedPost> {
        let (expected_author, expected_media) = self.expected_ids?;
        let mut saw_target_bucket = false;
        self.scanner.drain_completed_blocks(prefix, |block| {
            if contains_bytes(block, b"unified_stories_with_notes")
                && contains_bytes(block, expected_author.as_bytes())
                && contains_bytes(block, expected_media.as_bytes())
            {
                saw_target_bucket = true;
            }
        });
        if !saw_target_bucket || self.tries_left == 0 {
            return None;
        }
        self.tries_left -= 1;
        let html = String::from_utf8_lossy(prefix).into_owned();
        let url = ensure_absolute(self.post_path);
        let page = FetchedPage::from_html(url, html, self.post_path, true, false).ok()?;
        parse_page_for_story(
            ctx,
            self.post_path,
            &page,
            Some((expected_author, expected_media)),
        )
        .ok()
    }
}

fn parse_page(ctx: &ParserCtx, post_path: &str, page: &FetchedPage) -> FacebedResult<ParsedPost> {
    parse_page_for_story(ctx, post_path, page, None)
}

fn parse_page_for_story(
    ctx: &ParserCtx,
    post_path: &str,
    page: &FetchedPage,
    required_ids: Option<(&str, &str)>,
) -> FacebedResult<ParsedPost> {
    let html = page.document();
    let blocks = get_json_blocks(html, true);
    let (bucket, node) =
        find_story_bucket_and_node_for_story(&blocks, required_ids).ok_or_else(|| {
            // No bucket = expired or login wall. Treat as NoData (24h-old stories vanish).
            FacebedError::no_data(format!(
                "story unavailable for {} (expired or restricted)",
                post_path
            ))
        })?;

    let owner = bucket.get("owner");
    let author_name = owner
        .and_then(|o| val_str_at(o, "name"))
        .unwrap_or("")
        .to_owned();
    let author_id = owner
        .and_then(|o| val_str_at(o, "id"))
        .unwrap_or("")
        .to_owned();

    let date = node
        .get("creation_time")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let permalink = node
        .pointer("/story_card_info/permalink_info/uri")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| ensure_absolute(post_path));

    let media = node.pointer("/attachments/0/media").ok_or_else(|| {
        FacebedError::parse_with("Invalid story (media)", page.html.clone(), page.url.clone())
    })?;

    let (image_links, video_links, thumbnail) = story_media(media).ok_or_else(|| {
        FacebedError::parse_with(
            "Invalid story (no media url)",
            page.html.clone(),
            page.url.clone(),
        )
    })?;

    if ctx.is_banned(&author_id) {
        return Ok(banned_post(&permalink));
    }

    Ok(ParsedPost {
        author_name,
        author_id: owner.and_then(author_id_in_node),
        author_handle: owner.and_then(author_handle_in_node),
        author_avatar_url: owner.and_then(author_avatar_in_node),
        context: None,
        text: String::new(),
        allow_discord_markdown: false,
        image_links,
        url: permalink,
        date,
        likes: "null".into(),
        top_reaction_ids: Vec::new(),
        comments: "null".into(),
        shares: "null".into(),
        video_links,
        thumbnail,
    })
}

fn story_media(media: &Value) -> Option<(Vec<String>, Vec<String>, Option<String>)> {
    let preview = media
        .pointer("/preferred_thumbnail/image/uri")
        .and_then(Value::as_str)
        .or_else(|| media.pointer("/image/uri").and_then(Value::as_str));
    let video = media
        .get("playable_url_quality_hd")
        .and_then(Value::as_str)
        .or_else(|| media.get("playable_url").and_then(Value::as_str));

    match (video, preview) {
        (Some(video), preview) => Some((
            Vec::new(),
            vec![video.to_owned()],
            preview.map(str::to_owned),
        )),
        (None, Some(image)) => Some((vec![image.to_owned()], Vec::new(), None)),
        (None, None) => None,
    }
}

/// Find the `(bucket, story_node)` pair for the requested story.
/// First match wins — FB usually puts the relevant bucket in the largest block.
#[cfg(test)]
fn find_story_bucket_and_node(blocks: &[Value]) -> Option<(Value, Value)> {
    find_story_bucket_and_node_for_story(blocks, None)
}

fn story_node_matches_ids(node: &Value, expected_author: &str, expected_media: &str) -> bool {
    node.get("id")
        .is_some_and(|id| crate::parsers::util::value_matches_id(id, expected_media))
        || node
            .pointer("/story_card_info/permalink_info/uri")
            .and_then(Value::as_str)
            .and_then(|uri| url::Url::parse(uri).ok())
            .is_some_and(|parsed| {
                story_ids_from_path(parsed.path()) == Some((expected_author, expected_media))
            })
}

fn find_story_bucket_and_node_for_story(
    blocks: &[Value],
    required_ids: Option<(&str, &str)>,
) -> Option<(Value, Value)> {
    for bloc in blocks {
        for usn in jq::all(bloc, "unified_stories_with_notes") {
            let Some(edges) = usn.get("edges").and_then(|e| e.as_array()) else {
                continue;
            };
            // walk up: the bucket is the parent containing usn + owner
            let Some(bucket) = find_bucket_containing(bloc, usn) else {
                continue;
            };
            if let Some((expected_author, expected_media)) = required_ids {
                let owner_id = bucket.get("owner").and_then(author_id_in_node);
                if owner_id.as_deref() != Some(expected_author) {
                    continue;
                }
                let Some(node) = edges.iter().filter_map(|e| e.get("node")).find(|n| {
                    n.get("attachments").is_some()
                        && story_node_matches_ids(n, expected_author, expected_media)
                }) else {
                    continue;
                };
                return Some((bucket.clone(), node.clone()));
            }
            let Some(node) = edges.first().and_then(|e| e.get("node")) else {
                continue;
            };
            if node.get("attachments").is_none() {
                continue;
            }
            return Some((bucket.clone(), node.clone()));
        }
    }
    None
}

/// Locate the bucket object that owns this `unified_stories_with_notes`.
fn find_bucket_containing<'a>(root: &'a Value, needle: &Value) -> Option<&'a Value> {
    match root {
        Value::Object(map) => {
            if let Some(usn) = map.get("unified_stories_with_notes") {
                if std::ptr::eq(usn as *const _, needle as *const _) {
                    return Some(root);
                }
                // pointer equality won't work after a clone — fall back to structural match
                if usn == needle {
                    return Some(root);
                }
            }
            for v in map.values() {
                if let Some(found) = find_bucket_containing(v, needle) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for v in arr {
                if let Some(found) = find_bucket_containing(v, needle) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{find_story_bucket_and_node, story_media};
    use crate::parsers::util::{author_avatar_in_node, author_id_in_node};
    use serde_json::json;

    #[test]
    fn finds_bucket_and_story_node() {
        let blocks = vec![json!({
            "owner": {
                "id": "9",
                "name": "Story Owner",
                "profile_picture": {"uri": "https://img.example/story-owner.jpg"}
            },
            "unified_stories_with_notes": {
                "edges": [{"node": {
                    "creation_time": 123,
                    "attachments": [{"media": {"image": {"uri": "https://img.example/s.jpg"}}}]
                }}]
            }
        })];

        let (bucket, node) = find_story_bucket_and_node(&blocks).unwrap();
        assert_eq!(
            bucket.pointer("/owner/name").and_then(|v| v.as_str()),
            Some("Story Owner")
        );
        assert_eq!(
            node.get("creation_time").and_then(|v| v.as_i64()),
            Some(123)
        );
        let owner = bucket.get("owner").unwrap();
        assert_eq!(author_id_in_node(owner).as_deref(), Some("9"));
        assert_eq!(
            author_avatar_in_node(owner).as_deref(),
            Some("https://img.example/story-owner.jpg")
        );
    }

    #[test]
    fn video_story_keeps_its_preview_image_for_activity() {
        // Given
        let media = json!({
            "playable_url": "https://video.example/story.mp4",
            "preferred_thumbnail": {
                "image": {"uri": "https://img.example/story.jpg"}
            }
        });

        // When
        let (images, videos, thumbnail) = story_media(&media).unwrap();

        // Then
        assert!(images.is_empty());
        assert_eq!(videos, ["https://video.example/story.mp4"]);
        assert_eq!(thumbnail.as_deref(), Some("https://img.example/story.jpg"));
    }

    #[test]
    fn early_story_skips_other_and_same_author_wrong_media_before_target() {
        let path = "stories/999/abc123";
        let ctx = crate::parsers::fixtures::ctx();
        let other_author = r#"<script type="application/json" data-content-len="200" data-sjs>{"owner":{"id":"111","name":"Tray User"},"unified_stories_with_notes":{"edges":[{"node":{"id":"abc123","creation_time":100,"attachments":[{"media":{"image":{"uri":"https://img.example/tray.jpg"}}}]}}]}}</script>"#;
        let same_author_wrong_story = r#"<script type="application/json" data-content-len="250" data-sjs>{"owner":{"id":"999","name":"Target User"},"unified_stories_with_notes":{"edges":[{"node":{"id":"abc1234","story_card_info":{"permalink_info":{"uri":"https://www.facebook.com/stories/999/abc1234/"}},"creation_time":150,"attachments":[{"media":{"image":{"uri":"https://img.example/wrong-story.jpg"}}}]}}]}}</script>"#;
        let target = r#"<script type="application/json" data-content-len="500" data-sjs>{"owner":{"id":"999","name":"Target User"},"unified_stories_with_notes":{"edges":[{"node":{"id":"abc123","creation_time":200,"attachments":[{"media":{"image":{"uri":"https://img.example/target.jpg"}}}]}}]}}</script>"#;
        let trailing = r#"<script type="application/json" data-content-len="50" data-sjs>{"extra":true}</script>"#;
        let html = format!(
            "<html><head></head><body>\n{other_author}\n{same_author_wrong_story}\n{target}\n{trailing}\n</body></html>"
        );

        let mut early = super::EarlyStory::new(path);
        let (stopped_at, post) = (1..=html.len())
            .find_map(|len| {
                early
                    .try_complete(&ctx, &html.as_bytes()[..len])
                    .map(|post| (len, post))
            })
            .expect("story for requested author and media id must stop before trailing blocks");
        assert!(stopped_at < html.len() - trailing.len());
        assert_eq!(post.author_name, "Target User");
        assert_eq!(post.image_links, vec!["https://img.example/target.jpg"]);
    }
}
