use crate::error::{FacebedError, FacebedResult};
use crate::fetch::{get_json_blocks, FetchedPage};
use crate::jq;
use crate::parsers::util::{
    author_avatar_in_node, author_handle_in_node, author_id_in_node, b64_decode_ascii,
    contains_bytes, interaction_counts_with_reaction_ids, val_str_at, JsonBlockScanner,
};
use crate::parsers::{ParsedPost, Parser, ParserCtx};
use crate::url_clean::ensure_absolute;
use serde_json::Value;

pub struct SinglePhotoParser;

impl Parser for SinglePhotoParser {
    async fn process(&self, ctx: &ParserCtx, post_path: &str) -> FacebedResult<ParsedPost> {
        let mut early = EarlySinglePhoto::new(post_path);
        let page = ctx
            .fetcher
            .fetch_until(post_path, None, |bytes| early.try_complete(bytes))
            .await?;
        match early.post {
            Some(post) => Ok(post),
            None => parse_page(post_path, &page),
        }
    }
}

/// Zero-refetch early stop for `/photo` and `/photo.php` pages. Stops once the
/// content, interaction, and `prefetch_uris_v2` blocks have all streamed and
/// `parse_page` succeeds.
struct EarlySinglePhoto<'a> {
    post_path: &'a str,
    scanner: JsonBlockScanner,
    has_content: bool,
    has_interactions: bool,
    has_image: bool,
    tries_left: u8,
    post: Option<ParsedPost>,
}

impl<'a> EarlySinglePhoto<'a> {
    const MAX_TRIES: u8 = 4;

    fn new(post_path: &'a str) -> Self {
        Self {
            post_path,
            scanner: JsonBlockScanner::default(),
            has_content: false,
            has_interactions: false,
            has_image: false,
            tries_left: Self::MAX_TRIES,
            post: None,
        }
    }

    fn try_complete(&mut self, prefix: &[u8]) -> bool {
        let mut saw_relevant = false;
        self.scanner.drain_completed_blocks(prefix, |block| {
            let content = contains_bytes(block, b"message_preferred_body")
                && contains_bytes(block, b"container_story");
            let interactions = contains_bytes(block, b"comet_ufi_summary_and_actions_renderer");
            let image = contains_bytes(block, b"prefetch_uris_v2");
            if content {
                self.has_content = true;
            }
            if interactions {
                self.has_interactions = true;
            }
            if image {
                self.has_image = true;
            }
            if content || interactions || image {
                saw_relevant = true;
            }
        });
        if !saw_relevant
            || !self.has_content
            || !self.has_interactions
            || !self.has_image
            || self.tries_left == 0
        {
            return false;
        }
        self.tries_left -= 1;
        let html = String::from_utf8_lossy(prefix).into_owned();
        let url = ensure_absolute(self.post_path);
        match FetchedPage::from_html(url, html, self.post_path, true, false)
            .and_then(|page| parse_page(self.post_path, &page))
        {
            Ok(post) => {
                self.post = Some(post);
                true
            }
            Err(_) => false,
        }
    }
}

/// Parse an already-fetched photo page. Shared with [`crate::parsers::photocom`],
/// which lands here when a `type=3` link turns out to be a plain album photo.
pub(crate) fn parse_page(post_path: &str, page: &FetchedPage) -> FacebedResult<ParsedPost> {
    let html = page.document();
    let blocks = get_json_blocks(html, true);
    let content_node = get_content_node(&blocks).ok_or_else(|| {
        FacebedError::parse_with(
            "Cannot process post (cn)",
            page.html.clone(),
            page.url.clone(),
        )
    })?;
    let interaction = get_interactions_node(&blocks).ok_or_else(|| {
        FacebedError::parse_with(
            "Cannot process post (in)",
            page.html.clone(),
            page.url.clone(),
        )
    })?;
    let text = longest_post_text(&content_node);
    let owner = content_node.get("owner").unwrap_or(&Value::Null);
    let author = owner
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let date = content_node
        .get("created_time")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let interaction_ids = focal_interaction_ids(&content_node);
    let interaction_refs = interaction_ids
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let (likes, cmts, shares, top_reaction_ids) =
        interaction_counts_with_reaction_ids(&interaction, &interaction_refs)?;
    let image = get_single_image(&blocks).ok_or_else(|| {
        FacebedError::parse_with(
            "cannot find single image",
            page.html.clone(),
            page.url.clone(),
        )
    })?;

    Ok(ParsedPost {
        author_name: author,
        author_id: author_id_in_node(owner),
        author_handle: author_handle_in_node(owner),
        author_avatar_url: author_avatar_in_node(owner),
        context: None,
        text: text.trim().to_owned(),
        allow_discord_markdown: false,
        image_links: vec![image],
        url: ensure_absolute(post_path),
        date,
        likes,
        top_reaction_ids,
        comments: cmts,
        shares,
        video_links: Vec::new(),
        thumbnail: None,
    })
}

fn get_content_node(blocks: &[Value]) -> Option<Value> {
    for bloc in blocks {
        if jq::has(bloc, &["message_preferred_body", "container_story"]) {
            return jq::first(bloc, "data").cloned();
        }
    }
    None
}

fn longest_post_text(content_node: &Value) -> &str {
    [
        content_node.pointer("/message_preferred_body/text"),
        content_node.pointer("/container_story/message/text"),
        content_node.pointer("/message/text"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .filter(|text| !text.trim().is_empty())
    .max_by_key(|text| text.chars().count())
    .unwrap_or("")
}

fn get_interactions_node(blocks: &[Value]) -> Option<Value> {
    for bloc in blocks {
        if jq::has(bloc, &["comet_ufi_summary_and_actions_renderer"]) {
            return Some(bloc.clone());
        }
    }
    None
}

fn focal_interaction_ids(content_node: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    for key in ["id", "post_id", "photo_id", "story_fbid"] {
        if let Some(id) = content_node
            .get(key)
            .map(crate::parsers::util::val_str)
            .filter(|id| !id.is_empty())
        {
            if !ids.iter().any(|candidate| candidate == &id) {
                ids.push(id);
            }
        }
    }
    if let Some(story) = content_node.get("container_story") {
        for id in focal_interaction_ids(story) {
            if !ids.iter().any(|candidate| candidate == &id) {
                ids.push(id);
            }
        }
    }
    if let Some(id) = creation_story_post_id(content_node) {
        if !ids.iter().any(|candidate| candidate == &id) {
            ids.push(id);
        }
    }
    ids
}

fn creation_story_post_id(content_node: &Value) -> Option<String> {
    let encoded = content_node.pointer("/creation_story/id")?.as_str()?;
    let decoded = b64_decode_ascii(encoded)?;
    let id = decoded.strip_prefix("S:_I")?.rsplit(':').next()?;
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit())).then(|| id.to_owned())
}

fn get_single_image(blocks: &[Value]) -> Option<String> {
    for bloc in blocks {
        if jq::has(bloc, &["prefetch_uris_v2"]) {
            let first = jq::first(bloc, "prefetch_uris_v2")?.as_array()?.first()?;
            return val_str_at(first, "uri").map(str::to_owned);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{focal_interaction_ids, get_content_node, get_single_image, longest_post_text};
    use crate::parsers::util::{author_avatar_in_node, author_id_in_node};
    use serde_json::json;

    #[test]
    fn finds_content_node_and_single_image() {
        let blocks = vec![json!({
            "message_preferred_body": {},
            "container_story": {},
            "data": {"owner": {
                "id": "44",
                "name": "Photog",
                "profile_picture": {"uri": "https://img.example/photog.jpg"}
            }},
            "prefetch_uris_v2": [{"uri": "https://img.example/single.jpg"}]
        })];

        let content = get_content_node(&blocks).unwrap();
        let owner = content.get("owner").unwrap();
        assert_eq!(author_id_in_node(owner).as_deref(), Some("44"));
        assert_eq!(
            author_avatar_in_node(owner).as_deref(),
            Some("https://img.example/photog.jpg")
        );
        assert_eq!(
            get_single_image(&blocks).as_deref(),
            Some("https://img.example/single.jpg")
        );
    }

    #[test]
    fn focal_photo_id_binds_reactions_away_from_decoy_renderer() {
        let content = json!({
            "id": "photo-target",
            "owner": {"id": "owner-id"},
            "container_story": {"id": "story-target"}
        });
        let interactions = json!({
            "first": {"comet_ufi_summary_and_actions_renderer":
                {"feedback": {"subscription_target_id": "photo-decoy", "top_reactions": {"edges": [
                    {"node": {"id": "angry"}, "reaction_count": 999},
                    {"node": {"id": "wow"}, "reaction_count": 998}
                ]}}}},
            "second": {"comet_ufi_summary_and_actions_renderer":
                {"feedback": {"subscription_target_id": "photo-target", "top_reactions": {"edges": [
                    {"node": {"id": "like"}, "reaction_count": 4},
                    {"node": {"id": "love"}, "reaction_count": 3}
                ]}}}}
        });

        let ids = focal_interaction_ids(&content);
        let (_, _, _, reactions) = crate::parsers::util::interaction_counts_with_reaction_ids(
            &interactions,
            &ids.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .unwrap();

        assert_eq!(ids, vec!["photo-target", "story-target"]);
        assert_eq!(reactions.len(), 2);
        assert_eq!(reactions[0], crate::parsers::ReactionKind::Like);
        assert_eq!(reactions[1], crate::parsers::ReactionKind::Love);
    }

    #[test]
    fn creation_story_id_binds_parent_post_reactions() {
        let content = json!({
            "id": "photo-target",
            "creation_story": {"id": "UzpfSTEyMzQ6NTY3ODo1Njc4"}
        });
        let interactions = json!({
            "comet_ufi_summary_and_actions_renderer": {
                "feedback": {
                    "subscription_target_id": "5678",
                    "reaction_count": {"count": 8},
                    "comments_count_summary_renderer": {"feedback": {"comment_rendering_instance": {
                        "comments": {"total_count": 3}
                    }}},
                    "share_count": {"count": 2}
                }
            }
        });

        let ids = focal_interaction_ids(&content);
        let (likes, comments, shares, _) =
            crate::parsers::util::interaction_counts_with_reaction_ids(
                &interactions,
                &ids.iter().map(String::as_str).collect::<Vec<_>>(),
            )
            .expect("creation story parent must bind the focal renderer");

        assert_eq!(likes, "8");
        assert_eq!(comments, "3");
        assert_eq!(shares, "2");
    }

    #[test]
    fn prefers_full_caption_over_short_photo_preview() {
        let blocks = vec![json!({
            "message_preferred_body": {},
            "container_story": {},
            "data": {
                "message": {"text": "Short preview..."},
                "message_preferred_body": {
                    "text": "Full caption with every paragraph preserved for Discord."
                },
                "container_story": {
                    "message": {"text": "Medium caption"}
                }
            }
        })];
        let content = get_content_node(&blocks).expect("fixture must contain photo content");

        assert_eq!(
            longest_post_text(&content),
            "Full caption with every paragraph preserved for Discord."
        );
    }

    #[test]
    fn early_single_photo_stops_before_trailing_blocks() {
        use crate::parsers::fixtures::page;
        let trailing = "<script type=\"application/json\" data-content-len=\"99\" data-sjs>{\"comments\":[]}</script>\n";
        let html = include_str!("fixtures/album_photo.html")
            .replace("</body>", &format!("{trailing}</body>"));
        let path = "photo.php?fbid=1745486344243984&set=a.358099056316060&type=3";
        let full = super::parse_page(path, &page(html.clone(), path).unwrap()).unwrap();

        let mut early = super::EarlySinglePhoto::new(path);
        let stopped_at = (1..=html.len())
            .find(|&len| early.try_complete(&html.as_bytes()[..len]))
            .expect("complete single photo must stop before trailing blocks");

        assert!(stopped_at < html.len() - trailing.len());
        assert_eq!(format!("{:?}", early.post.unwrap()), format!("{full:?}"));
    }
}
