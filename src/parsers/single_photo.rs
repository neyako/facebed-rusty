use crate::error::{FacebedError, FacebedResult};
use crate::fetch::{get_json_blocks, EarlyFetch, FetchedPage};
use crate::jq;
use crate::parsers::util::{
    author_avatar_in_node, author_handle_in_node, author_id_in_node, b64_decode_ascii,
    contains_bytes, interaction_counts_with_reaction_ids, val_str_at, value_matches_id,
    JsonBlockScanner,
};
use crate::parsers::{ParsedPost, Parser, ParserCtx};
use crate::url_clean::ensure_absolute;
use serde_json::Value;
use url::Url;

pub struct SinglePhotoParser;

impl Parser for SinglePhotoParser {
    async fn process(&self, ctx: &ParserCtx, post_path: &str) -> FacebedResult<ParsedPost> {
        let mut early = EarlySinglePhoto::new(post_path);
        match ctx
            .fetcher
            .fetch_until_with(post_path, None, |bytes| early.try_complete(bytes))
            .await?
        {
            EarlyFetch::Early(post) => Ok(post),
            EarlyFetch::Full(page) => parse_page(post_path, &page),
        }
    }
}

/// Zero-refetch early stop for `/photo` and `/photo.php` pages. Stops once the
/// target `currMedia` image block, content block, and UFI block have streamed
/// and `parse_page` succeeds without falling back to `prefetch_uris_v2` (which
/// can carry UI icons, avatars, or comment stickers in larger blocks).
struct EarlySinglePhoto<'a> {
    post_path: &'a str,
    target_id: Option<String>,
    scanner: JsonBlockScanner,
    has_content: bool,
    has_interactions: bool,
    has_media: bool,
    tries_left: u8,
}

impl<'a> EarlySinglePhoto<'a> {
    const MAX_TRIES: u8 = 4;

    fn new(post_path: &'a str) -> Self {
        Self {
            post_path,
            target_id: photo_id_from_path(post_path),
            scanner: JsonBlockScanner::default(),
            has_content: false,
            has_interactions: false,
            has_media: false,
            tries_left: Self::MAX_TRIES,
        }
    }

    fn try_complete(&mut self, prefix: &[u8]) -> Option<ParsedPost> {
        let mut saw_relevant = false;
        let target_id = self.target_id.as_deref();
        self.scanner.drain_completed_blocks(prefix, |block| {
            let content = contains_bytes(block, b"message_preferred_body")
                && contains_bytes(block, b"container_story");
            let interactions = contains_bytes(block, b"comet_ufi_summary_and_actions_renderer");
            let media = contains_bytes(block, b"currMedia")
                && (contains_bytes(block, b"\"image\"")
                    || contains_bytes(block, b"\"viewer_image\"")
                    || contains_bytes(block, b"\"photo_image\""))
                && target_id.is_none_or(|id| contains_bytes(block, id.as_bytes()));
            if content {
                self.has_content = true;
            }
            if interactions {
                self.has_interactions = true;
            }
            if media {
                self.has_media = true;
            }
            if content || interactions || media {
                saw_relevant = true;
            }
        });
        if !saw_relevant
            || !self.has_content
            || !self.has_interactions
            || !self.has_media
            || self.tries_left == 0
        {
            return None;
        }
        self.tries_left -= 1;
        let html = String::from_utf8_lossy(prefix).into_owned();
        let url = ensure_absolute(self.post_path);
        FetchedPage::from_html(url, html, self.post_path, true, false)
            .and_then(|page| parse_page_inner(self.post_path, &page, false))
            .ok()
    }
}

/// Parse an already-fetched photo page. Shared with [`crate::parsers::photocom`],
/// which lands here when a `type=3` link turns out to be a plain album photo.
pub(crate) fn parse_page(post_path: &str, page: &FetchedPage) -> FacebedResult<ParsedPost> {
    parse_page_inner(post_path, page, true)
}

fn parse_page_inner(
    post_path: &str,
    page: &FetchedPage,
    allow_fallbacks: bool,
) -> FacebedResult<ParsedPost> {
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
    let target_id = photo_id_from_path(post_path)
        .or_else(|| content_node.get("id").and_then(numeric_id_from_value));
    let image =
        get_single_image(&blocks, target_id.as_deref(), allow_fallbacks).ok_or_else(|| {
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

fn numeric_id_from_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) => {
            Some(s.clone())
        }
        Value::Number(n) => n.as_u64().map(|id| id.to_string()),
        _ => None,
    }
}

fn photo_id_from_path(post_path: &str) -> Option<String> {
    let url = Url::parse(&ensure_absolute(post_path)).ok()?;
    url.query_pairs()
        .find(|(key, _)| key == "fbid")
        .map(|(_, value)| value.into_owned())
        .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))
}

fn is_static_ui_asset(uri: &str) -> bool {
    let Ok(parsed) = Url::parse(uri) else {
        return true;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return true;
    }
    let host_is_static = parsed
        .host_str()
        .is_some_and(|host| host.starts_with("static."));
    host_is_static || parsed.path().contains("/rsrc.php/")
}

fn is_usable_prefetch_photo(uri: &str) -> bool {
    if is_static_ui_asset(uri) {
        return false;
    }
    let Ok(parsed) = Url::parse(uri) else {
        return false;
    };
    let path = parsed.path();
    // Skip profile pictures (`-1` buckets) and comment stickers (`t39.1997-6`)
    // that Facebook bundles into sidebar/UFI `prefetch_uris_v2` arrays.
    !(path.contains("/t39.30808-1/")
        || path.contains("/t1.30497-1/")
        || path.contains("/t39.1997-6/"))
}

fn media_image_uri(media: &Value) -> Option<String> {
    for key in ["image", "viewer_image", "photo_image"] {
        if let Some(uri) = media
            .get(key)
            .and_then(|img| val_str_at(img, "uri"))
            .filter(|uri| !is_static_ui_asset(uri))
        {
            return Some(uri.to_owned());
        }
    }
    None
}

fn get_target_curr_media_image(blocks: &[Value], target_id: &str) -> Option<String> {
    for bloc in blocks {
        for media in jq::all(bloc, "currMedia") {
            if media
                .get("id")
                .is_some_and(|id| value_matches_id(id, target_id))
            {
                if let Some(uri) = media_image_uri(media) {
                    return Some(uri);
                }
            }
        }
    }
    None
}

fn get_fallback_curr_media_image(blocks: &[Value], target_id: Option<&str>) -> Option<String> {
    for bloc in blocks {
        for media in jq::all(bloc, "currMedia") {
            let id_allowed = target_id.is_none() || media.get("id").is_none_or(Value::is_null);
            if id_allowed {
                if let Some(uri) = media_image_uri(media) {
                    return Some(uri);
                }
            }
        }
    }
    None
}

fn block_has_target_curr_media(bloc: &Value, target_id: Option<&str>) -> bool {
    let Some(target_id) = target_id else {
        return false;
    };
    !jq::has(bloc, &["message_preferred_body"])
        && !jq::has(bloc, &["comet_ufi_summary_and_actions_renderer"])
        && jq::all(bloc, "currMedia").into_iter().any(|media| {
            media
                .get("id")
                .is_some_and(|id| value_matches_id(id, target_id))
        })
}

fn prefetch_photo_in_block(bloc: &Value, accept: impl Fn(&str) -> bool) -> Option<String> {
    for prefetch in jq::all(bloc, "prefetch_uris_v2") {
        let Some(entries) = prefetch.as_array() else {
            continue;
        };
        for entry in entries {
            if let Some(uri) = val_str_at(entry, "uri").filter(|uri| accept(uri)) {
                return Some(uri.to_owned());
            }
        }
    }
    None
}

fn get_single_image(
    blocks: &[Value],
    target_id: Option<&str>,
    allow_fallbacks: bool,
) -> Option<String> {
    if let Some(id) = target_id {
        if let Some(uri) = get_target_curr_media_image(blocks, id) {
            return Some(uri);
        }
    }
    if !allow_fallbacks {
        return None;
    }
    // Prefer a prefetch entry from the target `currMedia` block itself before
    // untargeted fallbacks (also preserving profile photos under `-1` buckets
    // without pulling author avatars from the sidebar or UFI comment media).
    for bloc in blocks {
        if jq::has(bloc, &["prefetch_uris_v2"]) && block_has_target_curr_media(bloc, target_id) {
            if let Some(uri) = prefetch_photo_in_block(bloc, |uri| !is_static_ui_asset(uri)) {
                return Some(uri);
            }
        }
    }
    if let Some(uri) = get_fallback_curr_media_image(blocks, target_id) {
        return Some(uri);
    }
    for bloc in blocks {
        if jq::has(bloc, &["prefetch_uris_v2"]) {
            if let Some(uri) = prefetch_photo_in_block(bloc, is_usable_prefetch_photo) {
                return Some(uri);
            }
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
            get_single_image(&blocks, None, true).as_deref(),
            Some("https://img.example/single.jpg")
        );
    }

    #[test]
    fn prefers_curr_media_over_prefetch_ui_icon_avatar_and_sticker() {
        let blocks = vec![
            json!({
                "comet_ufi_summary_and_actions_renderer": {},
                "extensions": {
                    "prefetch_uris_v2": [
                        {"uri": "https://scontent-sea5-1.xx.fbcdn.net/v/t39.1997-6/sticker.png"}
                    ]
                }
            }),
            json!({
                "message_preferred_body": {"text": "caption"},
                "container_story": {},
                "extensions": {
                    "prefetch_uris_v2": [
                        {"uri": "https://static.xx.fbcdn.net/rsrc.php/y4/r/vmLKgIYWGyK.webp"},
                        {"uri": "https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-1/avatar.jpg"}
                    ]
                }
            }),
            json!({
                "result": {
                    "data": {
                        "currMedia": {
                            "id": "999",
                            "__typename": "Photo",
                            "image": {"uri": "https://scontent-sea5-1.xx.fbcdn.net/v/t39.99422-6/wrong.png"}
                        }
                    }
                }
            }),
            json!({
                "result": {
                    "data": {
                        "currMedia": {
                            "id": "1763429421811587",
                            "__typename": "Photo",
                            "image": {"uri": "https://scontent-sea5-1.xx.fbcdn.net/v/t39.99422-6/real.png"}
                        }
                    }
                }
            }),
        ];

        assert_eq!(
            get_single_image(&blocks, Some("1763429421811587"), true).as_deref(),
            Some("https://scontent-sea5-1.xx.fbcdn.net/v/t39.99422-6/real.png")
        );
        // Without currMedia, prefetch fallback skips static icons, avatars, and stickers.
        assert_eq!(
            get_single_image(&blocks[..2], Some("1763429421811587"), true),
            None
        );
    }

    #[test]
    fn profile_photo_preserved_via_curr_media_and_target_curr_media_prefetch() {
        let profile_uri = "https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-1/profile-photo.jpg";
        let blocks = vec![
            json!({
                "comet_ufi_summary_and_actions_renderer": {},
                "extensions": {
                    "prefetch_uris_v2": [
                        {"uri": "https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/comment-photo.jpg"}
                    ]
                }
            }),
            json!({
                "result": {
                    "data": {
                        "currMedia": {
                            "id": "555",
                            "__typename": "Photo",
                            "image": {"uri": profile_uri}
                        }
                    }
                }
            }),
        ];
        assert_eq!(
            get_single_image(&blocks, Some("555"), true).as_deref(),
            Some(profile_uri)
        );

        // Even if currMedia lacks an inline image, its target-bound prefetch_uris_v2
        // beats a larger UFI block's comment photo and an ID-less currMedia decoy,
        // while preserving `-1` profile photos.
        let prefetch_only = vec![
            blocks[0].clone(),
            json!({
                "result": {
                    "data": {
                        "currMedia": {
                            "__typename": "Photo",
                            "image": {"uri": "https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/idless-decoy.jpg"}
                        }
                    }
                }
            }),
            json!({
                "result": {
                    "data": {"currMedia": {"id": "555", "__typename": "Photo"}},
                    "extensions": {"prefetch_uris_v2": [{"uri": profile_uri}]}
                }
            }),
        ];
        assert_eq!(
            get_single_image(&prefetch_only, Some("555"), true).as_deref(),
            Some(profile_uri)
        );
    }

    #[test]
    fn prefetch_fallback_preserves_size_order_when_content_block_has_real_photo() {
        let blocks = vec![
            json!({
                "message_preferred_body": {"text": "caption"},
                "container_story": {},
                "extensions": {
                    "prefetch_uris_v2": [
                        {"uri": "https://static.xx.fbcdn.net/rsrc.php/y4/r/vmLKgIYWGyK.webp"},
                        {"uri": "https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/content-photo.jpg"}
                    ]
                }
            }),
            json!({
                "comet_ufi_summary_and_actions_renderer": {},
                "extensions": {
                    "prefetch_uris_v2": [
                        {"uri": "https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/smaller-ufi-comment.jpg"}
                    ]
                }
            }),
        ];
        assert_eq!(
            get_single_image(&blocks, Some("123"), true).as_deref(),
            Some("https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/content-photo.jpg")
        );
    }

    #[test]
    fn non_numeric_fbid_and_null_or_relay_content_id_do_not_break_curr_media() {
        use crate::parsers::fixtures::page;
        for content_id in ["null", "\"UzpfSTEyMzQ6NTY3OA==\""] {
            let path = "photo.php?fbid=pfbid02abc&set=a.1";
            let html = format!(
                r#"<html><head></head><body>
<script type="application/json" data-content-len="70000" data-sjs>{{"result":{{"data":{{"id":{content_id},"container_story":{{"id":"999"}},"created_time":1790059466,"message_preferred_body":{{"text":"caption"}},"owner":{{"id":"1","name":"Page"}}}}}}}}</script>
<script type="application/json" data-content-len="170000" data-sjs>{{"result":{{"data":{{"comet_ufi_summary_and_actions_renderer":{{"feedback":{{"subscription_target_id":"999","reaction_count":{{"count":5}},"total_comment_count":1,"share_count":{{"count":2}}}}}}}}}}}}</script>
<script type="application/json" data-content-len="30000" data-sjs>{{"result":{{"data":{{"currMedia":{{"id":"1745486344243984","__typename":"Photo","image":{{"uri":"https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/real.jpg"}}}}}}}}}}</script>
</body></html>"#
            );
            // Early stop must not fire without a numeric target id.
            let mut early = super::EarlySinglePhoto::new(path);
            assert!(early.try_complete(html.as_bytes()).is_none());

            // Full parse still recovers the photo from currMedia.
            let post = super::parse_page(path, &page(html, path).unwrap()).unwrap();
            assert_eq!(
                post.image_links,
                vec!["https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/real.jpg"]
            );
        }
    }

    #[test]
    fn early_single_photo_waits_for_target_id_curr_media_over_idless_decoy() {
        let path = "photo.php?fbid=1745486344243984&set=a.358099056316060";
        let content = r#"<script type="application/json" data-content-len="70000" data-sjs>{"result":{"data":{"id":"1745486344243984","container_story":{},"created_time":1790059466,"message_preferred_body":{"text":"caption"},"owner":{"id":"1","name":"Page"}},"extensions":{"prefetch_uris_v2":[{"uri":"https://static.xx.fbcdn.net/rsrc.php/y4/r/vmLKgIYWGyK.webp"}]}}}</script>"#;
        let ufi = r#"<script type="application/json" data-content-len="170000" data-sjs>{"result":{"data":{"comet_ufi_summary_and_actions_renderer":{"feedback":{"subscription_target_id":"1745486344243984","reaction_count":{"count":5},"total_comment_count":1,"share_count":{"count":2}}}},"extensions":{"prefetch_uris_v2":[{"uri":"https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/comment-photo.jpg"}]}}}</script>"#;
        let idless_decoy = r#"<script type="application/json" data-content-len="35000" data-sjs>{"variables":{"nodeID":"1745486344243984"},"result":{"data":{"currMedia":{"__typename":"Photo","image":{"uri":"https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/decoy.jpg"}}}}}</script>"#;
        let curr_media = r#"<script type="application/json" data-content-len="30000" data-sjs>{"result":{"data":{"currMedia":{"id":"1745486344243984","__typename":"Photo","image":{"uri":"https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/real-photo.jpg"}}}}}</script>"#;
        let trailing = r#"<script type="application/json" data-content-len="99" data-sjs>{"comments":[]}</script>"#;
        let before_decoy = format!("<html><head></head><body>\n{content}\n{ufi}\n");
        let after_decoy = format!("{before_decoy}{idless_decoy}\n");
        let full_html = format!("{after_decoy}{curr_media}\n{trailing}\n</body></html>");

        let mut early = super::EarlySinglePhoto::new(path);
        assert!(
            early.try_complete(before_decoy.as_bytes()).is_none(),
            "must not stop early on prefetch_uris_v2 before currMedia arrives"
        );
        assert!(
            early.try_complete(after_decoy.as_bytes()).is_none(),
            "must not stop early on an id-less currMedia decoy"
        );
        let post = early
            .try_complete(&full_html.as_bytes()[..full_html.len() - trailing.len() - 15])
            .expect("must stop once id-matched currMedia arrives");
        assert_eq!(
            post.image_links,
            vec!["https://scontent-sea5-1.xx.fbcdn.net/v/t39.30808-6/real-photo.jpg"]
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
        let (stopped_at, early_post) = (1..=html.len())
            .find_map(|len| {
                early
                    .try_complete(&html.as_bytes()[..len])
                    .map(|post| (len, post))
            })
            .expect("complete single photo must stop before trailing blocks");

        assert!(stopped_at < html.len() - trailing.len());
        assert_eq!(format!("{early_post:?}"), format!("{full:?}"));
    }
}
