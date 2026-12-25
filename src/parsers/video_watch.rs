use crate::error::{FacebedError, FacebedResult};
use crate::fetch::{is_guest, EarlyFetch, FetchedPage, CANONICAL_LINK_SEL};
use crate::jq::{self, Tree};
use crate::parsers::util::{
    author_avatar_in_node, author_handle_in_node, author_id_in_node, contains_bytes, contains_id,
    direct_video_link, find_in_object_with_id, human_format, parse_timestamp, thumbnail_in_node,
    top_reactions_from_feedback, val_str_at, value_matches_id, video_link_in_node,
    JsonBlockScanner,
};
use crate::parsers::{ParsedPost, ParserCtx};
use crate::url_clean::ensure_absolute;
use regex::Regex;
use scraper::Html;
use serde_json::Value;
use std::sync::LazyLock;
use url::Url;

static WATCH_FEED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^https?://[^/]+/watch/?$").unwrap());

pub(crate) async fn process(ctx: &ParserCtx, post_path: &str) -> FacebedResult<ParsedPost> {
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

/// Early stop for a streaming watch page read as guest, the only layout
/// measured. Reads with a cookie go to the end.
///
/// Facebook splits the target over three JSON blocks (delivery, date, and
/// owner + feedback) whose order changes between reads. All three land by
/// ~70% of a ~1 MB page; the rest is comments and recommendations. Once each
/// has streamed, the prefix is parsed, and the read stops only when every
/// field is [`target_bound`]. Otherwise it reads to the end like a plain
/// fetch; it never refetches.
///
/// The blocks are the parts of one Relay response, each sent once. On all 9
/// recorded reads (2026-12-25) one part held the video and thumbnail and one
/// the date; the only later part about the target, the comments, held neither.
struct EarlyWatch<'a> {
    post_path: &'a str,
    /// `None` reads to the end.
    video_id: Option<String>,
    scanner: JsonBlockScanner,
    streamed: [bool; 3],
    tries_left: u8,
}

impl<'a> EarlyWatch<'a> {
    /// One per target block. They only decide when a parse is worth trying.
    const MARKERS: [&'static [u8]; 3] = [
        b"videoDelivery",
        b"creation_time",
        b"video_view_count_renderer",
    ];
    /// Bounds the prefix parses on a page that never completes.
    const MAX_TRIES: u8 = 6;

    fn new(post_path: &'a str) -> Self {
        Self {
            post_path,
            video_id: target_video_id(post_path).filter(|_| is_guest()),
            scanner: JsonBlockScanner::default(),
            streamed: [false; 3],
            tries_left: Self::MAX_TRIES,
        }
    }

    fn try_complete(&mut self, prefix: &[u8]) -> Option<ParsedPost> {
        let video_id = self.video_id.as_deref()?;
        let mut new_block = false;
        self.scanner.drain_completed_blocks(prefix, |block| {
            if !contains_bytes(block, video_id.as_bytes()) {
                return;
            }
            for (streamed, marker) in self.streamed.iter_mut().zip(Self::MARKERS) {
                if contains_bytes(block, marker) {
                    *streamed = true;
                    new_block = true;
                }
            }
        });
        if !new_block || self.streamed.contains(&false) || self.tries_left == 0 {
            return None;
        }
        self.tries_left -= 1;
        let html = String::from_utf8_lossy(prefix).into_owned();
        let url = ensure_absolute(self.post_path);
        let page = FetchedPage::from_html(url, html, self.post_path, true, false).ok()?;
        if !target_bound(page.json_block_texts(), video_id) {
            return None;
        }
        parse_page(self.post_path, &page).ok()
    }
}

/// Every field [`parse_page`] reads comes from an object carrying the target
/// id, so none of its page-wide fallbacks, which could pick a recommendation,
/// is in play. Text, counts and owner come from the content node alone: a
/// count missing there is missing on the full page too.
fn target_bound(blocks: &[impl Tree], video_id: &str) -> bool {
    fn has<T>(blocks: &[impl Tree], id: &str, extract: &impl Fn(&Value) -> Option<T>) -> bool {
        blocks
            .iter()
            .any(|block| find_in_object_with_id(block, id, extract).is_some())
    }
    target_content_node(blocks, video_id)
        .and_then(direct_owner_in_object)
        .is_some()
        && has(blocks, video_id, &direct_video_link)
        && has(blocks, video_id, &direct_creation_time)
        && has(blocks, video_id, &direct_thumbnail_in_object)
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

fn direct_creation_time(node: &Value) -> Option<i64> {
    node.get("creation_time")
        .and_then(parse_timestamp)
        .or_else(|| {
            let story = node.get("creation_story")?;
            story
                .get("creation_time")
                .and_then(parse_timestamp)
                .or_else(|| {
                    story
                        .pointer("/comet_sections/metadata")
                        .and_then(Value::as_array)?
                        .iter()
                        .find_map(|entry| {
                            entry
                                .pointer("/story/creation_time")
                                .and_then(parse_timestamp)
                        })
                })
        })
}

pub(crate) fn parse_page(post_path: &str, page: &FetchedPage) -> FacebedResult<ParsedPost> {
    let target_video_id = target_video_id(post_path);
    let blocks = page.json_block_texts();
    let content_node = get_content_node(
        blocks,
        page.document(),
        &page.html,
        &page.url,
        target_video_id.as_deref(),
    )?;
    let video_link =
        get_video_link(blocks, &content_node, target_video_id.as_deref()).ok_or_else(|| {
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
    let owner = get_op_owner(blocks, &content_node, &video_id).ok_or_else(|| {
        FacebedError::parse_with(
            "Invalid watch link (opn)",
            page.html.clone(),
            page.url.clone(),
        )
    })?;
    let op_name = owner_name_from_candidate(&owner).unwrap_or_default();
    let author_handle = author_handle_in_node(&owner).or_else(|| handle_by_id(blocks, &owner));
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
        .or_else(|| find_creation_time(blocks))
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
        .or_else(|| thumbnail_in_target_blocks(blocks, &video_id))
        .or_else(|| {
            blocks
                .iter()
                .find_map(|bloc| thumbnail_in_node(bloc.value()))
        });

    Ok(ParsedPost {
        author_name: op_name,
        author_id: author_id_in_node(&owner),
        author_handle,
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
        photo_set: None,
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
    blocks: &[impl Tree],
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
        .or_else(|| {
            let id = target_video_id?;
            blocks
                .iter()
                .filter(|block| contains_id(block, id))
                .find_map(video_link_in_node)
        })
        .or_else(|| blocks.iter().find_map(video_link_in_node))
}

fn thumbnail_in_target_blocks(blocks: &[impl Tree], video_id: &str) -> Option<String> {
    if video_id.is_empty() {
        return None;
    }
    blocks
        .iter()
        .filter(|block| contains_id(block, video_id))
        .find_map(|block| thumbnail_in_node(block.value()))
}

#[cfg(test)]
fn get_op_name(blocks: &[impl Tree], content_node: &Value, video_id: &str) -> Option<String> {
    get_op_owner(blocks, content_node, video_id).and_then(|owner| owner_name_from_candidate(&owner))
}

fn get_op_owner(blocks: &[impl Tree], content_node: &Value, video_id: &str) -> Option<Value> {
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
            if contains_id(bloc, video_id) {
                if let Some(owner) = owner_in_node(bloc.value()) {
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

/// The owner node has no profile link, but the video's story names the same
/// profile, by id, as its actor and links it. Saves the `profile.php` lookup.
/// Matches the owner's own id: `owner_as_page` holds a second one (the Page's)
/// that the actor does not carry.
fn handle_by_id(blocks: &[impl Tree], owner: &Value) -> Option<String> {
    let id = val_str_at(owner, "id").filter(|id| !id.is_empty())?;
    blocks
        .iter()
        .find_map(|bloc| find_in_object_with_id(bloc, id, &author_handle_in_node))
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

fn get_content_node(
    blocks: &[impl Tree],
    html: &Html,
    raw_html: &str,
    url: &str,
    target_video_id: Option<&str>,
) -> FacebedResult<Value> {
    if let Some(video_id) = target_video_id {
        if let Some(data) = target_content_node(blocks, video_id) {
            return Ok(data.clone());
        }
        if let Some(data) = blocks.iter().find_map(|bloc| {
            result_data(bloc).filter(|data| {
                contains_id(data, video_id)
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
    if let Some(el) = html.select(&CANONICAL_LINK_SEL).next() {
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

fn target_content_node<'a>(blocks: &'a [impl Tree], video_id: &str) -> Option<&'a Value> {
    blocks.iter().find_map(|bloc| {
        result_data(bloc).filter(|data| {
            data.get("id")
                .is_some_and(|id| value_matches_id(id, video_id))
                && jq::has(
                    *data,
                    &["comment_rendering_instance", "video_view_count_renderer"],
                )
        })
    })
}

fn result_data(block: &impl Tree) -> Option<&Value> {
    // Nearly every block has a `result`; the video's also has this key in it.
    if !jq::has(block, &["video_view_count_renderer"]) {
        return None;
    }
    jq::first(block, "result")?.get("data")
}

fn find_creation_time(blocks: &[impl Tree]) -> Option<i64> {
    blocks
        .iter()
        .find_map(|node| jq::first(node, "creation_time").and_then(parse_timestamp))
}

#[cfg(test)]
mod tests {
    use super::{
        get_content_node, get_op_name, get_op_owner, get_video_link, handle_by_id, target_video_id,
    };
    use crate::fetch::ACCOUNT_OVERRIDE;
    use crate::parsers::fixtures::page;
    use crate::parsers::util::{author_avatar_in_node, author_id_in_node};
    use crate::parsers::ParsedPost;
    use scraper::Html;
    use serde_json::{json, Value};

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
        let blocks: Vec<Value> = vec![];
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
    fn handle_comes_from_the_node_with_the_owners_id() {
        let owner = json!({
            "id": "100",
            "owner_as_page": {"id": "200", "name": "Same Name"}
        });
        let actor = |id: &str, url: &str| {
            json!({"creation_story": {"actors": [
                {"id": id, "name": "Same Name", "url": url}
            ]}})
        };
        let namesake = actor("999", "https://www.facebook.com/namesake");
        let blocks = [
            namesake.clone(),
            json!({"owner": owner}),
            actor("100", "https://www.facebook.com/right.page"),
        ];
        assert_eq!(handle_by_id(&blocks, &owner).as_deref(), Some("right.page"));

        // No link by that id, or no vanity name in it: `profile.php` decides.
        assert_eq!(handle_by_id(&[namesake], &owner), None);
        let unnamed = actor("100", "https://www.facebook.com/profile.php?id=100");
        assert_eq!(handle_by_id(&[unnamed], &owner), None);
        assert_eq!(handle_by_id(&blocks, &json!({"name": "Same Name"})), None);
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

    const WATCH_PATH: &str = "tintucvtv24/videos/1510336304185822/";

    /// The page_video fixture with the ids the minimizer dropped put back, plus
    /// a recommendation block (the first line) whose OWN id is 999999 but that
    /// mentions the target id in a nested next-up reference, AND a second decoy
    /// recommendation nested inside the target content_node itself.
    fn page_with_decoys() -> String {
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
        target_blocks.replace("<body>\n", &format!("<body>\n{decoy}"))
    }

    fn full_read(html: &str) -> ParsedPost {
        let page = page(html.to_owned(), WATCH_PATH).unwrap();
        super::parse_page(WATCH_PATH, &page).unwrap()
    }

    /// Streams `blocks` one at a time: how many were read and the early post.
    fn stream(blocks: &[&str]) -> Option<(usize, ParsedPost)> {
        let mut early = super::EarlyWatch::new(WATCH_PATH);
        let mut prefix = String::from("<html><head></head><body>\n");
        blocks.iter().enumerate().find_map(|(i, block)| {
            prefix.push_str(block);
            Some((i + 1, early.try_complete(prefix.as_bytes())?))
        })
    }

    fn early_read(blocks: &[&str]) -> Option<(usize, ParsedPost)> {
        ACCOUNT_OVERRIDE.sync_scope(None, || stream(blocks))
    }

    fn script_lines(html: &str) -> Vec<&str> {
        html.lines().filter(|l| l.starts_with("<script")).collect()
    }

    fn permutations<'a>(items: &[&'a str]) -> Vec<Vec<&'a str>> {
        if items.is_empty() {
            return vec![Vec::new()];
        }
        (0..items.len())
            .flat_map(|i| {
                let mut rest = items.to_vec();
                let first = rest.remove(i);
                permutations(&rest).into_iter().map(move |mut tail| {
                    tail.insert(0, first);
                    tail
                })
            })
            .collect()
    }

    #[test]
    fn early_stop_matches_full_read_in_every_block_order() {
        let html = page_with_decoys();
        let full = format!("{:?}", full_read(&html));
        let blocks = script_lines(&html);
        let decoy = blocks[0];
        for order in permutations(&blocks) {
            let (read, post) = early_read(&order).expect("a complete video stops early");
            assert_eq!(format!("{post:?}"), full);
            // It stops on the last target block, whatever came before it.
            let last_target = order.iter().rposition(|b| *b != decoy).unwrap();
            assert_eq!(read, last_target + 1);
        }
    }

    #[test]
    fn early_stop_keeps_a_video_without_counts() {
        let html = page_with_decoys()
            .replace(r#""reaction_count":{"count":101741},"#, "")
            .replace(r#""total_comment_count":9629,"#, "");
        let (_, post) = early_read(&script_lines(&html)).unwrap();
        assert_eq!(post.likes, "null");
        assert_eq!(format!("{post:?}"), format!("{:?}", full_read(&html)));
    }

    #[test]
    fn early_stop_reads_on_while_a_field_is_not_bound_to_the_target() {
        let html = page_with_decoys();
        for (field, renamed) in [
            (r#""owner":{"owner_as_page""#, r#""other":{"owner_as_page""#),
            (
                r#""progressive_urls":[{"progressive_url":"https://sc"#,
                r#""other":[{"url":"https://sc"#,
            ),
            (r#""creation_time":1790340004"#, r#""other":1790340004"#),
            (
                r#""preferred_thumbnail":{"image":{"uri":"https://sc"#,
                r#""other":{"image":{"uri":"https://sc"#,
            ),
            (
                r#""video_view_count_renderer":{}},"owner":{"owner_as_page""#,
                r#""other":{}},"owner":{"owner_as_page""#,
            ),
        ] {
            let unbound = html.replace(field, renamed);
            assert_ne!(unbound, html, "{field}");
            for order in permutations(&script_lines(&unbound)) {
                assert!(early_read(&order).is_none(), "{field}");
            }
        }
        // Without an id in the URL there is nothing to bind to.
        ACCOUNT_OVERRIDE.sync_scope(None, || {
            assert!(super::EarlyWatch::new("watch")
                .try_complete(html.as_bytes())
                .is_none());
        });
    }

    #[test]
    fn only_guest_reads_stop_early() {
        let html = page_with_decoys();
        let blocks = script_lines(&html);
        assert!(early_read(&blocks).is_some());
        assert!(ACCOUNT_OVERRIDE
            .sync_scope(Some(0), || stream(&blocks))
            .is_none());
        assert!(stream(&blocks).is_none());
    }

    /// A later block about the target, larger than the ones the embed reads.
    fn with_late_comments() -> String {
        let block = r#"<script type="application/json" data-content-len="60000" data-sjs>{"result":{"data":{"feedback":{"associated_video":{"id":"1510336304185822"},"reaction_count":{"count":7},"comment_rendering_instance":{}},"parent_post_story":{"attachments":[{"media":{"id":"1510336304185822","owner":{"id":"7","name":"Other Name"}}}]}}}}</script>"#;
        page_with_decoys().replace("</body>", &format!("{block}\n</body>"))
    }

    #[test]
    fn late_larger_comments_block_changes_nothing() {
        let html = with_late_comments();
        let blocks = script_lines(&html);
        let (read, post) = early_read(&blocks).unwrap();
        assert_eq!(read, blocks.len() - 1);
        assert_eq!(format!("{post:?}"), format!("{:?}", full_read(&html)));
    }

    #[test]
    fn parse_watch_ignores_decoy_recommendations() {
        let full = full_read(&page_with_decoys());

        assert_eq!(full.author_name, "VTV24");
        assert!(full.video_links[0].contains("fbcdn.net"));
        assert!(full
            .thumbnail
            .as_deref()
            .is_some_and(|t| t.contains("fbcdn.net")));
        assert_eq!(full.date, 1790340004);
    }
}
