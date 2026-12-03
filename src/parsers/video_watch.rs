use crate::error::{FacebedError, FacebedResult};
use crate::fetch::{get_json_blocks, EarlyFetch, FetchedPage};
use crate::jq;
use crate::parsers::util::{
    author_avatar_in_node, author_handle_in_node, author_id_in_node, contains_bytes, human_format,
    thumbnail_in_node, top_reactions_from_feedback, val_str_at, video_link_in_node,
    JsonBlockScanner,
};
use crate::parsers::{ParsedPost, Parser, ParserCtx};
use crate::url_clean::ensure_absolute;
use regex::Regex;
use scraper::{Html, Selector};
use serde_json::Value;
use std::sync::LazyLock;
use url::Url;

pub struct VideoWatchParser;

static WATCH_FEED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^https?://[^/]+/watch/?$").unwrap());

impl Parser for VideoWatchParser {
    async fn process(&self, ctx: &ParserCtx, post_path: &str) -> FacebedResult<ParsedPost> {
        let mut early = EarlyWatch::new(post_path);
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

/// Zero-refetch early stop for `/watch` and `<page>/videos/<id>` pages.
/// Only stops early when the requested video id is known and every extracted
/// piece (content node, video delivery, owner, thumbnail, creation_time) is
/// bound to that id — never via generic fallbacks that could match an earlier
/// recommended video. Otherwise reads to EOF like a plain fetch.
struct EarlyWatch<'a> {
    post_path: &'a str,
    target_video_id: Option<String>,
    scanner: JsonBlockScanner,
    has_content: bool,
    has_media: bool,
    has_date: bool,
    tries_left: u8,
}

impl<'a> EarlyWatch<'a> {
    const MAX_TRIES: u8 = 6;

    fn new(post_path: &'a str) -> Self {
        Self {
            post_path,
            target_video_id: target_video_id(post_path),
            scanner: JsonBlockScanner::default(),
            has_content: false,
            has_media: false,
            has_date: false,
            tries_left: Self::MAX_TRIES,
        }
    }

    fn try_complete(&mut self, prefix: &[u8]) -> Option<ParsedPost> {
        let target_id = self.target_video_id.as_deref()?;
        let mut saw_relevant = false;
        self.scanner.drain_completed_blocks(prefix, |block| {
            if !contains_bytes(block, target_id.as_bytes()) {
                return;
            }
            let content = contains_bytes(block, b"comment_rendering_instance")
                && contains_bytes(block, b"video_view_count_renderer");
            let media = contains_bytes(block, b"videoDeliveryResponseFragment")
                || contains_bytes(block, b"videoDeliveryLegacyFields")
                || contains_bytes(block, b"playable_url");
            let date = contains_bytes(block, b"creation_time");
            if content {
                self.has_content = true;
            }
            if media {
                self.has_media = true;
            }
            if date {
                self.has_date = true;
            }
            if content || media || date {
                saw_relevant = true;
            }
        });
        if !saw_relevant
            || !self.has_content
            || !self.has_media
            || !self.has_date
            || self.tries_left == 0
        {
            return None;
        }
        self.tries_left -= 1;
        let html = String::from_utf8_lossy(prefix).into_owned();
        let url = ensure_absolute(self.post_path);
        let parsed = FetchedPage::from_html(url, html, self.post_path, true, false)
            .ok()
            .and_then(|page| parse_page_strict(self.post_path, &page, target_id));
        parsed.filter(watch_complete)
    }
}

fn watch_complete(post: &ParsedPost) -> bool {
    post.date != 0 && post.thumbnail.is_some() && post.likes != "null"
}

/// Target-bound parse used by [`EarlyWatch`]: `content_node` must carry
/// `target_id` as its own `id`, and every field pulled from other blocks must
/// come from an object whose own `id` matches `target_id`, so a recommendation
/// block that merely mentions `target_id` in a nested reference can never
/// trigger an early stop.
fn parse_page_strict(post_path: &str, page: &FetchedPage, target_id: &str) -> Option<ParsedPost> {
    let blocks = get_json_blocks(page.document(), true);
    let content_node = blocks
        .iter()
        .find_map(|bloc| {
            result_data(bloc).filter(|data| {
                data.get("id")
                    .is_some_and(|id| crate::parsers::util::value_matches_id(id, target_id))
                    && jq::has(
                        data,
                        &["comment_rendering_instance", "video_view_count_renderer"],
                    )
            })
        })?
        .clone();
    let video_link = direct_video_link(&content_node).or_else(|| {
        blocks
            .iter()
            .find_map(|bloc| find_in_object_with_id(bloc, target_id, &direct_video_link))
    })?;
    let owner = direct_owner_in_object(&content_node).or_else(|| {
        blocks
            .iter()
            .find_map(|bloc| find_in_object_with_id(bloc, target_id, &direct_owner_in_object))
    })?;
    let op_name = owner_name_from_candidate(&owner)?;
    let date = direct_creation_time(&content_node).or_else(|| {
        blocks
            .iter()
            .find_map(|bloc| find_in_object_with_id(bloc, target_id, &direct_creation_time))
    })?;
    let thumbnail = direct_thumbnail_in_object(&content_node).or_else(|| {
        blocks
            .iter()
            .find_map(|bloc| find_in_object_with_id(bloc, target_id, &direct_thumbnail_in_object))
    })?;
    let text = content_node
        .pointer("/title/text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let likes = content_node
        .pointer("/feedback/reaction_count/count")
        .cloned()
        .unwrap_or(Value::Null);
    let cmts = content_node
        .pointer("/feedback/total_comment_count")
        .cloned()
        .unwrap_or(Value::Null);
    let top_reaction_ids =
        top_reactions_from_feedback(content_node.get("feedback").unwrap_or(&Value::Null));

    Some(ParsedPost {
        author_name: op_name,
        author_id: author_id_in_node(&owner),
        author_handle: author_handle_in_node(&owner),
        author_avatar_url: author_avatar_in_node(&owner),
        context: None,
        text,
        allow_discord_markdown: false,
        image_links: Vec::new(),
        url: ensure_absolute(post_path),
        date,
        likes: human_format(&likes),
        top_reaction_ids,
        comments: human_format(&cmts),
        shares: "null".into(),
        video_links: vec![video_link],
        thumbnail: Some(thumbnail),
    })
}

fn find_in_object_with_id<T>(
    node: &Value,
    target_id: &str,
    extract: &impl Fn(&Value) -> Option<T>,
) -> Option<T> {
    match node {
        Value::Object(map) => {
            if node
                .get("id")
                .is_some_and(|id| crate::parsers::util::value_matches_id(id, target_id))
            {
                if let Some(found) = extract(node) {
                    return Some(found);
                }
            }
            map.values()
                .find_map(|child| find_in_object_with_id(child, target_id, extract))
        }
        Value::Array(values) => values
            .iter()
            .find_map(|child| find_in_object_with_id(child, target_id, extract)),
        _ => None,
    }
}

fn direct_video_link(node: &Value) -> Option<String> {
    if let Some(progressive_urls) = node
        .get("videoDeliveryResponseFragment")
        .and_then(|fragment| fragment.get("videoDeliveryResponseResult"))
        .and_then(|result| result.get("progressive_urls"))
        .and_then(Value::as_array)
    {
        for entry in progressive_urls {
            if let Some(url) = entry
                .get("progressive_url")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                return Some(url.to_owned());
            }
        }
    }
    if let Some(legacy) = node.get("videoDeliveryLegacyFields") {
        for key in ["browser_native_hd_url", "browser_native_sd_url"] {
            if let Some(url) = legacy
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                return Some(url.to_owned());
            }
        }
    }
    for key in ["playable_url_quality_hd", "playable_url"] {
        if let Some(url) = node
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            return Some(url.to_owned());
        }
    }
    None
}

fn direct_owner_in_object(node: &Value) -> Option<Value> {
    for key in ["video_owner", "owner", "owning_profile", "owner_as_page"] {
        if let Some(owner) = node.get(key) {
            if owner_name_from_candidate(owner).is_some() {
                return Some(owner.clone());
            }
        }
    }
    if let Some(arr) = node.get("actors").and_then(Value::as_array) {
        for actor in arr {
            if owner_name_from_candidate(actor).is_some() {
                return Some(actor.clone());
            }
        }
    }
    None
}

fn direct_thumbnail_in_object(node: &Value) -> Option<String> {
    for path in [
        "/preferred_thumbnail/image/uri",
        "/thumbnailImage/uri",
        "/image/uri",
    ] {
        if let Some(uri) = node
            .pointer(path)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(uri.to_owned());
        }
    }
    None
}

fn parse_timestamp_value(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn direct_creation_time(node: &Value) -> Option<i64> {
    node.get("creation_time")
        .and_then(parse_timestamp_value)
        .or_else(|| {
            let story = node.get("creation_story")?;
            story
                .get("creation_time")
                .and_then(parse_timestamp_value)
                .or_else(|| {
                    story
                        .pointer("/comet_sections/metadata")
                        .and_then(Value::as_array)?
                        .iter()
                        .find_map(|entry| {
                            entry
                                .pointer("/story/creation_time")
                                .and_then(parse_timestamp_value)
                        })
                })
        })
}

pub(crate) fn parse_page(post_path: &str, page: &FetchedPage) -> FacebedResult<ParsedPost> {
    let html = page.document();
    let blocks = get_json_blocks(html, true);
    let target_video_id = target_video_id(post_path);
    let content_node = get_content_node(
        &blocks,
        html,
        &page.html,
        &page.url,
        target_video_id.as_deref(),
    )?;
    let video_link = get_video_link(&blocks, &content_node, target_video_id.as_deref())
        .ok_or_else(|| {
            FacebedError::parse_with(
                "Invalid watch link (vn)",
                page.html.clone(),
                page.url.clone(),
            )
        })?;

    let post_url = ensure_absolute(post_path);
    let video_id = val_str_at(&content_node, "id")
        .map(str::to_owned)
        .or(target_video_id)
        .unwrap_or_default();
    let owner = get_op_owner(&blocks, &content_node, &video_id).ok_or_else(|| {
        FacebedError::parse_with(
            "Invalid watch link (opn)",
            page.html.clone(),
            page.url.clone(),
        )
    })?;
    let op_name = owner_name_from_candidate(&owner).unwrap_or_default();
    let text = content_node
        .pointer("/title/text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let likes = content_node
        .pointer("/feedback/reaction_count/count")
        .cloned()
        .unwrap_or(Value::Null);
    let cmts = content_node
        .pointer("/feedback/total_comment_count")
        .cloned()
        .unwrap_or(Value::Null);
    let top_reaction_ids =
        top_reactions_from_feedback(content_node.get("feedback").unwrap_or(&Value::Null));
    let date = direct_creation_time(&content_node)
        .or_else(|| {
            (!video_id.is_empty()).then(|| {
                blocks
                    .iter()
                    .find_map(|bloc| find_in_object_with_id(bloc, &video_id, &direct_creation_time))
            })?
        })
        .or_else(|| find_creation_time(&blocks))
        .ok_or_else(|| {
            FacebedError::parse_with("cannot find date", page.html.clone(), page.url.clone())
        })?;

    let thumbnail = direct_thumbnail_in_object(&content_node)
        .or_else(|| {
            (!video_id.is_empty()).then(|| {
                blocks.iter().find_map(|bloc| {
                    find_in_object_with_id(bloc, &video_id, &direct_thumbnail_in_object)
                })
            })?
        })
        .or_else(|| thumbnail_in_node(&content_node))
        .or_else(|| thumbnail_in_target_blocks(&blocks, &video_id))
        .or_else(|| blocks.iter().find_map(thumbnail_in_node));

    Ok(ParsedPost {
        author_name: op_name,
        author_id: author_id_in_node(&owner),
        author_handle: author_handle_in_node(&owner),
        author_avatar_url: author_avatar_in_node(&owner),
        context: None,
        text,
        allow_discord_markdown: false,
        image_links: Vec::new(),
        url: post_url,
        date,
        likes: human_format(&likes),
        top_reaction_ids,
        comments: human_format(&cmts),
        shares: "null".into(),
        video_links: vec![video_link],
        thumbnail,
    })
}

fn target_video_id(post_path: &str) -> Option<String> {
    let parsed = Url::parse(&ensure_absolute(post_path)).ok()?;
    if parsed.path().trim_start_matches('/').starts_with("watch") {
        if let Some(v) = parsed
            .query_pairs()
            .find(|(k, _)| k == "v")
            .map(|(_, v)| v.into_owned())
            .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
        {
            return Some(v);
        }
    }
    parsed
        .path_segments()?
        .rfind(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
        .map(str::to_owned)
}

fn get_video_link(
    blocks: &[Value],
    content_node: &Value,
    target_video_id: Option<&str>,
) -> Option<String> {
    direct_video_link(content_node)
        .or_else(|| {
            let id = target_video_id?;
            blocks
                .iter()
                .find_map(|block| find_in_object_with_id(block, id, &direct_video_link))
        })
        .or_else(|| video_link_in_node(content_node))
        .or_else(|| video_link_in_target_blocks(blocks, target_video_id?))
        .or_else(|| blocks.iter().find_map(video_link_in_node))
}

fn video_link_in_target_blocks(blocks: &[Value], video_id: &str) -> Option<String> {
    blocks
        .iter()
        .find_map(|block| find_in_object_with_id(block, video_id, &direct_video_link))
        .or_else(|| {
            blocks
                .iter()
                .filter(|block| block_mentions_id(block, video_id))
                .find_map(video_link_in_node)
        })
}

fn thumbnail_in_target_blocks(blocks: &[Value], video_id: &str) -> Option<String> {
    if video_id.is_empty() {
        return None;
    }
    blocks
        .iter()
        .filter(|block| block_mentions_id(block, video_id))
        .find_map(thumbnail_in_node)
}

#[cfg(test)]
fn get_op_name(blocks: &[Value], content_node: &Value, video_id: &str) -> Option<String> {
    get_op_owner(blocks, content_node, video_id).and_then(|owner| owner_name_from_candidate(&owner))
}

fn get_op_owner(blocks: &[Value], content_node: &Value, video_id: &str) -> Option<Value> {
    if let Some(owner) = direct_owner_in_object(content_node) {
        return Some(owner);
    }
    if !video_id.is_empty() {
        if let Some(owner) = blocks
            .iter()
            .find_map(|bloc| find_in_object_with_id(bloc, video_id, &direct_owner_in_object))
        {
            return Some(owner);
        }
    }
    if let Some(owner) = owner_in_node(content_node) {
        return Some(owner);
    }
    if !video_id.is_empty() {
        for bloc in blocks {
            if block_mentions_id(bloc, video_id) {
                if let Some(owner) = owner_in_node(bloc) {
                    return Some(owner);
                }
            }
        }
    }
    for bloc in blocks {
        if jq::has(bloc, &["is_additional_profile_plus"]) {
            if let Some(owner) = jq::first(bloc, "owner") {
                if owner_name_from_candidate(owner).is_some() {
                    return Some(owner.clone());
                }
            }
        }
    }
    for bloc in blocks {
        if let Some(owner) = jq::first(bloc, "owner") {
            if owner.is_object() && owner_name_from_candidate(owner).is_some() {
                return Some(owner.clone());
            }
        }
    }
    None
}

fn owner_in_node(node: &Value) -> Option<Value> {
    for key in ["video_owner", "owner", "owning_profile", "owner_as_page"] {
        if let Some(owner) = node.get(key) {
            if owner_name_from_candidate(owner).is_some() {
                return Some(owner.clone());
            }
        }
    }
    for key in ["video_owner", "owner", "owning_profile", "owner_as_page"] {
        for owner in jq::all(node, key) {
            if owner_name_from_candidate(owner).is_some() {
                return Some(owner.clone());
            }
        }
    }
    for actors in jq::all(node, "actors") {
        if let Some(arr) = actors.as_array() {
            for actor in arr {
                if owner_name_from_candidate(actor).is_some() {
                    return Some(actor.clone());
                }
            }
        }
    }
    None
}

fn owner_name_from_candidate(owner: &Value) -> Option<String> {
    if let Some(name) = val_str_at(owner, "name").filter(|s| !s.is_empty()) {
        return Some(name.to_owned());
    }
    if let Some(name) = owner
        .get("owner_as_page")
        .and_then(|v| val_str_at(v, "name"))
        .filter(|s| !s.is_empty())
    {
        return Some(name.to_owned());
    }
    None
}

fn block_mentions_id(block: &Value, needle: &str) -> bool {
    jq::all(block, "id")
        .into_iter()
        .any(|value| crate::parsers::util::value_matches_id(value, needle))
}

fn get_content_node(
    blocks: &[Value],
    html: &Html,
    raw_html: &str,
    url: &str,
    target_video_id: Option<&str>,
) -> FacebedResult<Value> {
    if let Some(video_id) = target_video_id {
        if let Some(data) = blocks.iter().find_map(|bloc| {
            result_data(bloc).filter(|data| {
                data.get("id")
                    .is_some_and(|id| crate::parsers::util::value_matches_id(id, video_id))
                    && jq::has(
                        data,
                        &["comment_rendering_instance", "video_view_count_renderer"],
                    )
            })
        }) {
            return Ok(data.clone());
        }
        if let Some(data) = blocks.iter().find_map(|bloc| {
            result_data(bloc).filter(|data| {
                block_mentions_id(data, video_id)
                    && jq::has(
                        data,
                        &["comment_rendering_instance", "video_view_count_renderer"],
                    )
            })
        }) {
            return Ok(data.clone());
        }
    }
    for bloc in blocks {
        if jq::has(
            bloc,
            &["comment_rendering_instance", "video_view_count_renderer"],
        ) {
            if let Some(d) = jq::first(bloc, "result").and_then(|r| r.get("data")) {
                return Ok(d.clone());
            }
        }
    }
    let canonical_sel = Selector::parse("link[rel=canonical]").unwrap();
    if let Some(el) = html.select(&canonical_sel).next() {
        if let Some(href) = el.value().attr("href") {
            if WATCH_FEED_RE.is_match(href) {
                return Err(FacebedError::no_data(
                    "Facebook served generic watch feed instead of specific video",
                ));
            }
        }
    }
    Err(FacebedError::parse_with(
        "Invalid watch link (cn)",
        raw_html.to_owned(),
        url.to_owned(),
    ))
}

fn result_data(block: &Value) -> Option<&Value> {
    jq::first(block, "result")?.get("data")
}

fn creation_time_in_node(node: &Value) -> Option<i64> {
    let v = jq::first(node, "creation_time")?;
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn find_creation_time(blocks: &[Value]) -> Option<i64> {
    blocks.iter().find_map(creation_time_in_node)
}

#[cfg(test)]
mod tests {
    use super::{get_content_node, get_op_name, get_op_owner, get_video_link, target_video_id};
    use crate::parsers::util::{author_avatar_in_node, author_id_in_node};
    use scraper::Html;
    use serde_json::json;

    #[test]
    fn op_name_prefers_content_node_owner() {
        let blocks = vec![json!({"owner": {"id": "wrong", "name": "Wrong Sidebar"}})];
        let content = json!({
            "id": "123",
            "owner": {
                "id": "right",
                "name": "Right Creator",
                "profile_picture": {"uri": "https://img.example/watch.jpg"}
            }
        });

        assert_eq!(
            get_op_name(&blocks, &content, "123").as_deref(),
            Some("Right Creator")
        );
        let owner = get_op_owner(&blocks, &content, "123").unwrap();
        assert_eq!(author_id_in_node(&owner).as_deref(), Some("right"));
        assert_eq!(
            author_avatar_in_node(&owner).as_deref(),
            Some("https://img.example/watch.jpg")
        );
    }

    #[test]
    fn op_name_uses_matching_video_block_before_page_owner() {
        let content = json!({"id": "123"});
        let blocks = vec![
            json!({"owner": {"id": "wrong", "name": "Wrong Sidebar"}}),
            json!({
                "id": "123",
                "payload": {
                    "video_owner": {"id": "right", "name": "Right Creator"}
                }
            }),
        ];

        assert_eq!(
            get_op_name(&blocks, &content, "123").as_deref(),
            Some("Right Creator")
        );
    }

    #[test]
    fn op_name_uses_owner_as_page_inside_content_owner() {
        let blocks = vec![];
        let content = json!({
            "id": "123",
            "owner": {
                "__isVideoOwner": "Video",
                "id": "owner-id",
                "owner_as_page": {"id": "page-id", "name": "Right Page"}
            }
        });

        assert_eq!(
            get_op_name(&blocks, &content, "123").as_deref(),
            Some("Right Page")
        );
    }

    #[test]
    fn content_node_prefers_requested_video_over_related_feed_item() {
        let blocks = vec![
            json!({
                "result": {"data": {
                    "id": "999",
                    "feedback": {
                        "comment_rendering_instance": {},
                        "video_view_count_renderer": {}
                    }
                }}
            }),
            json!({
                "result": {"data": {
                    "id": "123",
                    "feedback": {
                        "comment_rendering_instance": {},
                        "video_view_count_renderer": {}
                    }
                }}
            }),
        ];
        let html = Html::parse_document("");
        let content = get_content_node(&blocks, &html, "", "", Some("123")).unwrap();

        assert_eq!(content.get("id").and_then(|v| v.as_str()), Some("123"));
    }

    #[test]
    fn video_link_prefers_requested_video_over_related_feed_item() {
        let content = json!({"id": "123"});
        let blocks = vec![
            json!({
                "id": "999",
                "videoDeliveryResponseFragment": {
                    "videoDeliveryResponseResult": {
                        "progressive_urls": [{"progressive_url": "https://wrong.example/video.mp4"}]
                    }
                }
            }),
            json!({
                "id": "123",
                "videoDeliveryResponseFragment": {
                    "videoDeliveryResponseResult": {
                        "progressive_urls": [{"progressive_url": "https://right.example/video.mp4"}]
                    }
                }
            }),
        ];

        assert_eq!(
            get_video_link(&blocks, &content, Some("123")).as_deref(),
            Some("https://right.example/video.mp4")
        );
    }

    #[test]
    fn target_video_id_reads_watch_query_and_page_video_path() {
        assert_eq!(
            target_video_id("watch?v=2000020650901604").as_deref(),
            Some("2000020650901604")
        );
        assert_eq!(
            target_video_id("some.page/videos/some-title/123456/").as_deref(),
            Some("123456")
        );
    }

    #[test]
    fn early_watch_stops_before_trailing_comments_and_ignores_decoy_recommendations() {
        use crate::parsers::fixtures::page;
        // Prepend a recommendation block whose OWN id is 999999 but that
        // mentions the target id in a nested next-up reference, AND nest a
        // second decoy recommendation inside the target content_node itself;
        // both EarlyWatch and full parse_page must ignore both decoys.
        let decoy = "<script type=\"application/json\" data-content-len=\"99999\" data-sjs>{\"result\":{\"data\":{\"id\":\"999999\",\"next_video\":{\"id\":\"1510336304185822\"},\"owner\":{\"name\":\"Wrong Channel\"},\"creation_time\":1700000000,\"preferred_thumbnail\":{\"image\":{\"uri\":\"https://img.example/wrong.jpg\"}},\"videoDeliveryResponseFragment\":{\"videoDeliveryResponseResult\":{\"progressive_urls\":[{\"progressive_url\":\"https://video.example/wrong.mp4\"}]}},\"feedback\":{\"reaction_count\":{\"count\":5},\"total_comment_count\":1,\"comment_rendering_instance\":{},\"video_view_count_renderer\":{}}}}}</script>\n";
        let nested_decoy = r#""recommended":{"id":"888888","owner":{"name":"Nested Wrong"},"creation_time":1600000000,"preferred_thumbnail":{"image":{"uri":"https://img.example/nested-wrong.jpg"}},"videoDeliveryResponseFragment":{"videoDeliveryResponseResult":{"progressive_urls":[{"progressive_url":"https://video.example/nested-wrong.mp4"}]}}},"#;
        let target_blocks = include_str!("fixtures/page_video.html")
            .replace(
                r#""preferred_thumbnail""#,
                r#""id":"1510336304185822","preferred_thumbnail""#,
            )
            .replace(
                r#""media":{"creation_story""#,
                r#""media":{"id":"1510336304185822","creation_story""#,
            )
            .replace(
                r#""data":{"feedback":{"#,
                &format!(r#""data":{{"id":"1510336304185822",{nested_decoy}"feedback":{{"#),
            );
        let trailing = "<script type=\"application/json\" data-content-len=\"99\" data-sjs>{\"comments\":[]}</script>\n";
        let html = target_blocks
            .replace("<body>\n", &format!("<body>\n{decoy}"))
            .replace("</body>", &format!("{trailing}</body>"));
        let path = "tintucvtv24/videos/1510336304185822/";
        let full = super::parse_page(path, &page(html.clone(), path).unwrap()).unwrap();

        let mut early = super::EarlyWatch::new(path);
        let (stopped_at, early_post) = (1..=html.len())
            .find_map(|len| {
                early
                    .try_complete(&html.as_bytes()[..len])
                    .map(|post| (len, post))
            })
            .expect("target-bound watch page must stop before trailing blocks");

        assert!(stopped_at < html.len() - trailing.len());
        assert_eq!(early_post.author_name, "VTV24");
        assert_eq!(early_post.author_name, full.author_name);
        assert!(early_post.video_links[0].contains("fbcdn.net"));
        assert_eq!(early_post.video_links, full.video_links);
        assert!(early_post
            .thumbnail
            .as_deref()
            .is_some_and(|t| t.contains("fbcdn.net")));
        assert_eq!(early_post.thumbnail, full.thumbnail);
        assert_eq!(early_post.date, 1790340004);
        assert_eq!(early_post.date, full.date);
    }
}
