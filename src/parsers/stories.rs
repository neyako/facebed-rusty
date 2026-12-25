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
use crate::fetch::FetchedPage;
use crate::jq::{self, Tree};
use crate::parsers::util::{
    author_avatar_in_node, author_handle_in_node, author_id_in_node, val_str_at, value_matches_id,
};
use crate::parsers::{banned_post, ParsedPost, ParserCtx};
use crate::url_clean::ensure_absolute;
use serde_json::Value;

pub(crate) async fn process(ctx: &ParserCtx, post_path: &str) -> FacebedResult<ParsedPost> {
    let page = ctx.fetcher.fetch(post_path).await?;
    parse_page(ctx, post_path, &page)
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

fn parse_page(ctx: &ParserCtx, post_path: &str, page: &FetchedPage) -> FacebedResult<ParsedPost> {
    let blocks = page.json_block_texts();
    let requested = story_ids_from_path(post_path);
    let (bucket, node) = requested
        .and_then(|ids| find_story_bucket_and_node_for_story(blocks, Some(ids)))
        .or_else(|| find_story_bucket_and_node_for_story(blocks, None))
        .ok_or_else(|| {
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
        photo_set: None,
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
fn find_story_bucket_and_node(blocks: &[impl Tree]) -> Option<(Value, Value)> {
    find_story_bucket_and_node_for_story(blocks, None)
}

fn story_node_matches_ids(node: &Value, expected_author: &str, expected_media: &str) -> bool {
    node.get("id")
        .is_some_and(|id| value_matches_id(id, expected_media))
        || node
            .pointer("/story_card_info/permalink_info/uri")
            .and_then(Value::as_str)
            .and_then(|uri| url::Url::parse(uri).ok())
            .is_some_and(|parsed| {
                story_ids_from_path(parsed.path()) == Some((expected_author, expected_media))
            })
}

fn find_story_bucket_and_node_for_story(
    blocks: &[impl Tree],
    required_ids: Option<(&str, &str)>,
) -> Option<(Value, Value)> {
    let mut objects = Vec::new();
    for bloc in blocks {
        let Some(bloc) = bloc.holding("unified_stories_with_notes") else {
            continue;
        };
        objects.clear();
        jq::enumerate(bloc, &mut objects);
        for &bucket in &objects {
            let Some(edges) = bucket
                .pointer("/unified_stories_with_notes/edges")
                .and_then(Value::as_array)
            else {
                continue;
            };
            if let Some((expected_author, expected_media)) = required_ids {
                if bucket.get("owner").and_then(author_id_in_node).as_deref()
                    != Some(expected_author)
                {
                    continue;
                }
                if let Some(node) = edges.iter().filter_map(|e| e.get("node")).find(|n| {
                    n.get("attachments").is_some()
                        && story_node_matches_ids(n, expected_author, expected_media)
                }) {
                    return Some((bucket.clone(), node.clone()));
                }
                continue;
            }
            if let Some(node) = edges
                .first()
                .and_then(|e| e.get("node"))
                .filter(|n| n.get("attachments").is_some())
            {
                return Some((bucket.clone(), node.clone()));
            }
        }
    }
    None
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
    fn story_parse_skips_other_and_same_author_wrong_media_before_target() {
        let path = "stories/999/abc123";
        let ctx = crate::parsers::fixtures::ctx();
        let other_author = r#"<script type="application/json" data-content-len="200" data-sjs>{"owner":{"id":"111","name":"Tray User"},"unified_stories_with_notes":{"edges":[{"node":{"id":"abc123","creation_time":100,"attachments":[{"media":{"image":{"uri":"https://img.example/tray.jpg"}}}]}}]}}</script>"#;
        let same_author_wrong_story = r#"<script type="application/json" data-content-len="250" data-sjs>{"owner":{"id":"999","name":"Target User"},"unified_stories_with_notes":{"edges":[{"node":{"id":"abc1234","story_card_info":{"permalink_info":{"uri":"https://www.facebook.com/stories/999/abc1234/"}},"creation_time":150,"attachments":[{"media":{"image":{"uri":"https://img.example/wrong-story.jpg"}}}]}}]}}</script>"#;
        let target = r#"<script type="application/json" data-content-len="500" data-sjs>{"owner":{"id":"999","name":"Target User"},"unified_stories_with_notes":{"edges":[{"node":{"id":"abc123","creation_time":200,"attachments":[{"media":{"image":{"uri":"https://img.example/target.jpg"}}}]}}]}}</script>"#;
        let html = format!(
            "<html><head></head><body>\n{other_author}\n{same_author_wrong_story}\n{target}\n</body></html>"
        );

        let page = crate::parsers::fixtures::page(html, path).unwrap();
        let post = super::parse_page(&ctx, path, &page).unwrap();
        assert_eq!(post.author_name, "Target User");
        assert_eq!(post.image_links, vec!["https://img.example/target.jpg"]);
    }
}
