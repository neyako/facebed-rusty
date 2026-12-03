use crate::error::{FacebedError, FacebedResult};
use crate::fetch::{get_json_blocks, EarlyFetch, FetchedPage};
use crate::jq;
use crate::parsers::util::{
    author_avatar_in_node, author_handle_in_node, author_id_in_node, contains_bytes, human_format,
    top_reactions_from_feedback, val_str_at, JsonBlockScanner,
};
use crate::parsers::{single_photo, ParsedPost, Parser, ParserCtx};
use serde_json::Value;

pub struct PhotocomParser;

impl Parser for PhotocomParser {
    async fn process(&self, ctx: &ParserCtx, post_path: &str) -> FacebedResult<ParsedPost> {
        let mut early = EarlyPhotocom::new(post_path);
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

/// Zero-refetch early stop for `?type=3` image-in-comment pages. Never stops
/// early on the single-photo fallback, because an `attached_comment` block may
/// arrive later; plain album photos read to EOF and fall back as before.
struct EarlyPhotocom<'a> {
    post_path: &'a str,
    scanner: JsonBlockScanner,
    has_content: bool,
    has_reactions: bool,
    tries_left: u8,
}

impl<'a> EarlyPhotocom<'a> {
    const MAX_TRIES: u8 = 4;

    fn new(post_path: &'a str) -> Self {
        Self {
            post_path,
            scanner: JsonBlockScanner::default(),
            has_content: false,
            has_reactions: false,
            tries_left: Self::MAX_TRIES,
        }
    }

    fn try_complete(&mut self, prefix: &[u8]) -> Option<ParsedPost> {
        let mut saw_relevant = false;
        self.scanner.drain_completed_blocks(prefix, |block| {
            if !contains_bytes(block, b"attached_comment") {
                return;
            }
            if contains_bytes(block, b"unified_reactors") {
                self.has_reactions = true;
            } else {
                self.has_content = true;
            }
            saw_relevant = true;
        });
        if !saw_relevant || !self.has_content || !self.has_reactions || self.tries_left == 0 {
            return None;
        }
        self.tries_left -= 1;
        let html = String::from_utf8_lossy(prefix).into_owned();
        let url = crate::url_clean::ensure_absolute(self.post_path);
        FetchedPage::from_html(url, html, self.post_path, true, false)
            .and_then(|page| parse_photocom_only(&page))
            .ok()
            .flatten()
    }
}

pub(crate) fn parse_page(post_path: &str, page: &FetchedPage) -> FacebedResult<ParsedPost> {
    // `type=3` also tags plain album photos (`photo.php?fbid=..&set=a.<album>`).
    // Those pages carry no attached comment; embed them as a single photo.
    match parse_photocom_only(page)? {
        Some(post) => Ok(post),
        None => single_photo::parse_page(post_path, page),
    }
}

fn parse_photocom_only(page: &FetchedPage) -> FacebedResult<Option<ParsedPost>> {
    let html = page.document();
    let blocks = get_json_blocks(html, true);
    let Some(content) = get_content_node(&blocks) else {
        return Ok(None);
    };
    let data = content
        .get("data")
        .ok_or_else(|| FacebedError::parse("missing data"))?;
    let attached_comment = data
        .get("attached_comment")
        .ok_or_else(|| FacebedError::parse("missing attached_comment"))?;
    let body = attached_comment.get("preferred_body");
    let text = body
        .and_then(|b| b.get("text"))
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_owned();
    let owner = data.get("owner").unwrap_or(&Value::Null);
    let owner_name = owner
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let date = data
        .get("created_time")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let (image, url) = get_attached_image_and_url(&blocks).ok_or_else(|| {
        FacebedError::parse_with(
            "Cannot process photocom (iau)",
            page.html.clone(),
            page.url.clone(),
        )
    })?;
    let reactions_count = get_reaction_count(&blocks).ok_or_else(|| {
        FacebedError::parse_with(
            "Cannot process photocom (rc)",
            page.html.clone(),
            page.url.clone(),
        )
    })?;
    let top_reaction_ids = get_reaction_feedback(&blocks)
        .map(top_reactions_from_feedback)
        .unwrap_or_default();

    Ok(Some(ParsedPost {
        author_name: format!("{} (💬)", owner_name),
        author_id: author_id_in_node(owner),
        author_handle: author_handle_in_node(owner),
        author_avatar_url: author_avatar_in_node(owner),
        context: None,
        text,
        allow_discord_markdown: false,
        image_links: vec![image],
        url,
        date,
        likes: human_format(&reactions_count.into()),
        top_reaction_ids,
        comments: "null".into(),
        shares: "null".into(),
        video_links: Vec::new(),
        thumbnail: None,
    }))
}

fn get_content_node(blocks: &[Value]) -> Option<Value> {
    blocks.iter().find_map(|bloc| {
        if !jq::has(bloc, &["attached_comment"]) || jq::has(bloc, &["unified_reactors"]) {
            return None;
        }
        jq::first(bloc, "result")
            .filter(|result| {
                !result
                    .pointer("/data/attached_comment")
                    .is_none_or(Value::is_null)
            })
            .cloned()
    })
}

fn get_reaction_count(blocks: &[Value]) -> Option<i64> {
    for bloc in blocks {
        if jq::has(bloc, &["attached_comment", "unified_reactors"]) {
            return jq::first(bloc, "unified_reactors")?.get("count")?.as_i64();
        }
    }
    None
}

fn get_reaction_feedback(blocks: &[Value]) -> Option<&Value> {
    blocks.iter().find_map(|bloc| {
        if !jq::has(bloc, &["attached_comment", "unified_reactors"]) {
            return None;
        }
        jq::first(bloc, "currMedia")
            .and_then(|media| media.get("attached_comment"))
            .and_then(|comment| comment.get("feedback"))
    })
}

fn get_attached_image_and_url(blocks: &[Value]) -> Option<(String, String)> {
    for bloc in blocks {
        if jq::has(bloc, &["attached_comment", "unified_reactors"]) {
            let cur = jq::first(bloc, "currMedia")?;
            let image = val_str_at(cur.get("image")?, "uri")?.to_owned();
            let url = val_str_at(cur.get("attached_comment")?.get("feedback")?, "url")?.to_owned();
            return Some((image, url));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{get_attached_image_and_url, get_content_node, get_reaction_count};
    use crate::parsers::util::{author_avatar_in_node, author_id_in_node};
    use serde_json::json;

    #[test]
    fn finds_reaction_count_and_attached_image() {
        let blocks = vec![
            json!({
                "attached_comment": {},
                "result": {"data": {"attached_comment": {"id": "c1"}, "owner": {
                    "id": "55",
                    "name": "Comment Owner",
                    "profile_picture_depth_0": {"uri": "https://img.example/comment-owner.jpg"}
                }}}
            }),
            json!({
                "attached_comment": {},
                "unified_reactors": {"count": 5},
                "currMedia": {
                    "image": {"uri": "https://img.example/comment.jpg"},
                    "attached_comment": {"feedback": {"url": "https://www.facebook.com/c"}}
                }
            }),
        ];

        assert_eq!(get_reaction_count(&blocks), Some(5));
        let content = get_content_node(&blocks).unwrap();
        let owner = content.pointer("/data/owner").unwrap();
        assert_eq!(author_id_in_node(owner).as_deref(), Some("55"));
        assert_eq!(
            author_avatar_in_node(owner).as_deref(),
            Some("https://img.example/comment-owner.jpg")
        );
        assert_eq!(
            get_attached_image_and_url(&blocks),
            Some((
                "https://img.example/comment.jpg".to_string(),
                "https://www.facebook.com/c".to_string()
            ))
        );
    }

    #[test]
    fn album_photo_without_attached_comment_has_no_content_node() {
        let blocks = vec![json!({
            "attached_comment": null,
            "result": {"data": {"attached_comment": null, "owner": {"name": "Page"}}}
        })];
        assert!(get_content_node(&blocks).is_none());
    }

    #[test]
    fn early_photocom_stops_on_attached_comment_and_never_on_album_fallback() {
        let path = "photo.php?fbid=1&set=a.2&type=3";
        // Plain album photo has no attached_comment -> EarlyPhotocom must not stop early.
        let album_html = include_str!("fixtures/album_photo.html");
        let mut album_early = super::EarlyPhotocom::new(path);
        assert!(album_early.try_complete(album_html.as_bytes()).is_none());

        // Real photocom stops before trailing blocks and matches full parse.
        let b1 = r#"<script type="application/json" data-content-len="200" data-sjs>{"attached_comment":{},"result":{"data":{"attached_comment":{"preferred_body":{"text":"nice"}},"created_time":1750000000,"owner":{"id":"55","name":"Commenter"}}}}</script>"#;
        let b2 = r#"<script type="application/json" data-content-len="210" data-sjs>{"attached_comment":{},"unified_reactors":{"count":5},"currMedia":{"image":{"uri":"https://img.example/c.jpg"},"attached_comment":{"feedback":{"url":"https://www.facebook.com/c"}}}}</script>"#;
        let trailing = r#"<script type="application/json" data-content-len="50" data-sjs>{"extra":true}</script>"#;
        let html = format!("<html><head></head><body>\n{b1}\n{b2}\n{trailing}\n</body></html>");
        let full = super::parse_page(
            path,
            &crate::parsers::fixtures::page(html.clone(), path).unwrap(),
        )
        .unwrap();

        let mut early = super::EarlyPhotocom::new(path);
        let (stopped_at, early_post) = (1..=html.len())
            .find_map(|len| {
                early
                    .try_complete(&html.as_bytes()[..len])
                    .map(|post| (len, post))
            })
            .expect("photocom must stop before trailing blocks");
        assert!(stopped_at < html.len() - trailing.len());
        assert_eq!(format!("{early_post:?}"), format!("{full:?}"));
    }
}
