use crate::error::{FacebedError, FacebedResult};
use crate::fetch::{is_guest, EarlyFetch, FetchedPage, JsonBlockText};
use crate::jq;
use crate::parsers::json_post::{parse_comment_parent, parse_fetched_post};
use crate::parsers::util::{
    author_avatar_in_node, author_handle_in_node, author_id_in_node, b64_decode_ascii,
    contains_bytes, human_format, images_from_post, thumbnail_in_node, val_str_at,
    value_matches_id, video_link_in_node, videos_from_post, JsonBlockScanner,
};
use crate::parsers::{banned_post, ParsedPost, ParserCtx, PostContext};
use crate::url_clean::ensure_absolute;
use serde_json::Value;
use url::Url;

/// The `comment_id` query value, if present and non-empty.
pub(crate) fn comment_id_in(path: &str) -> Option<String> {
    let url = Url::parse(&ensure_absolute(path)).ok()?;
    url.query_pairs()
        .find(|(k, _)| k == "comment_id")
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.is_empty())
}

/// Any object with a comment body and an author is a candidate comment node.
fn candidate_comment_nodes(bloc: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    for edges in jq::all(bloc, "edges") {
        let Some(arr) = edges.as_array() else {
            continue;
        };
        for edge in arr {
            if let Some(node) = edge.get("node") {
                if node.get("preferred_body").is_some() && node.get("author").is_some() {
                    out.push(node);
                }
            }
        }
    }
    // Single highlighted-comment shapes outside edges lists.
    for key in ["comment", "attached_comment"] {
        for node in jq::all(bloc, key) {
            if node.get("preferred_body").is_some() && node.get("author").is_some() {
                out.push(node);
            }
        }
    }
    out
}

fn node_matches_id(node: &Value, comment_id: &str) -> bool {
    let needle = format!("comment_id={comment_id}");
    node_has_id(node, comment_id)
        || jq::all(node, "url")
            .into_iter()
            .any(|url| url.as_str().is_some_and(|s| s.contains(&needle)))
}

/// The node is this very comment. A reply's URL names the comment it answers
/// too, so a URL match alone does not prove that.
fn node_has_id(node: &Value, comment_id: &str) -> bool {
    if node
        .get("legacy_fbid")
        .is_some_and(|v| value_matches_id(v, comment_id))
    {
        return true;
    }
    if let Some(id) = node.get("id").and_then(|v| v.as_str()) {
        if let Some(decoded) = b64_decode_ascii(id) {
            if decoded.starts_with("comment:") && decoded.ends_with(&format!("_{comment_id}")) {
                return true;
            }
        }
    }
    false
}

fn find_comment_node<'a>(blocks: &'a [JsonBlockText], comment_id: &str) -> Option<&'a Value> {
    blocks
        .iter()
        // Decoded blocks stay in memory, so decode only those with comments.
        .filter(|b| b.text.contains("preferred_body"))
        .filter_map(JsonBlockText::json)
        .flat_map(|b| candidate_comment_nodes(b))
        .find(|n| node_matches_id(n, comment_id))
}

/// Comment permalink URL: the node's own feedback URL when FB provides one
/// (it points at the comment, not just the post), else the request URL.
fn comment_url(node: &Value, post_path: &str) -> String {
    for url_val in jq::all(node, "url") {
        if let Some(s) = url_val.as_str() {
            if s.starts_with("https://") && s.contains("comment_id=") {
                return s.to_owned();
            }
        }
    }
    ensure_absolute(post_path)
}

fn comment_reactions(node: &Value) -> Value {
    for key in ["reactors", "unified_reactors"] {
        if let Some(count) = jq::first(node, key).and_then(|r| r.get("count")) {
            return count.clone();
        }
    }
    Value::Null
}

fn parsed_post_from_comment(
    node: &Value,
    post_path: &str,
    parent: Option<&ParsedPost>,
) -> FacebedResult<ParsedPost> {
    let author = node
        .get("author")
        .ok_or_else(|| FacebedError::parse("comment author missing (cau)"))?;
    let author_name = val_str_at(author, "name")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FacebedError::parse("comment author name missing (cau)"))?;
    let text = node
        .pointer("/preferred_body/text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let date = node
        .get("created_time")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let image_links = images_from_post(node);
    let mut video_links = videos_from_post(node);
    if video_links.is_empty() {
        if let Some(link) = video_link_in_node(node) {
            video_links.push(link);
        }
    }
    let thumbnail = if video_links.is_empty() {
        None
    } else {
        jq::all(node, "media")
            .into_iter()
            .find_map(thumbnail_in_node)
            .or_else(|| thumbnail_in_node(node))
    };

    Ok(ParsedPost {
        author_name: format!("{author_name} (💬)"),
        author_id: author_id_in_node(author),
        author_handle: author_handle_in_node(author),
        author_avatar_url: author_avatar_in_node(author),
        context: parent.map(|post| PostContext {
            author_name: post.author_name.clone(),
            text: post.text.clone(),
            url: post.url.clone(),
        }),
        text,
        allow_discord_markdown: false,
        image_links,
        url: comment_url(node, post_path),
        date,
        likes: human_format(&comment_reactions(node)),
        top_reaction_ids: Vec::new(),
        comments: "null".into(),
        shares: "null".into(),
        video_links,
        thumbnail,
        photo_set: None,
    })
}

pub enum CommentRead {
    Found(Box<ParsedPost>),
    /// Deep replies and stale ids aren't server-rendered. The page still
    /// carries the post, so the caller can embed that instead.
    Missing(FetchedPage),
}

pub(crate) async fn process(ctx: &ParserCtx, post_path: &str) -> FacebedResult<CommentRead> {
    let comment_id = comment_id_in(post_path)
        .ok_or_else(|| FacebedError::parse("comment path without comment_id"))?;
    // Only guest pages are known to carry the comment once, next to its post.
    let page = if is_guest() {
        let mut early = EarlyComment::new(post_path, &comment_id);
        let read = ctx
            .fetcher
            .fetch_until_with(post_path, None, |bytes| early.try_complete(ctx, bytes));
        match read.await? {
            EarlyFetch::Early(post) => return Ok(CommentRead::Found(Box::new(post))),
            EarlyFetch::Full(page) => page,
        }
    } else {
        ctx.fetcher.fetch(post_path).await?
    };
    let Some(node) = find_comment_node(page.json_block_texts(), &comment_id) else {
        return Ok(CommentRead::Missing(page));
    };
    let parent = parse_fetched_post(ctx, post_path, &page).ok();
    parse_comment(ctx, post_path, node, parent.as_ref())
        .map(|post| CommentRead::Found(Box::new(post)))
        .map_err(|e| match e {
            FacebedError::Parse { message, .. } => {
                FacebedError::parse_with(message, page.html.clone(), page.url.clone())
            }
            other => other,
        })
}

fn parse_comment(
    ctx: &ParserCtx,
    post_path: &str,
    node: &Value,
    parent: Option<&ParsedPost>,
) -> FacebedResult<ParsedPost> {
    if let Some(author_id) = node.get("author").and_then(author_id_in_node) {
        if ctx.is_banned(&author_id) {
            return Ok(banned_post(&ensure_absolute(post_path)));
        }
    }
    parsed_post_from_comment(node, post_path, parent)
}

/// Early stop for a streaming comment page.
///
/// A guest page of a busy post is ~7.9 MB, but the comment and its post share
/// one block at ~0.75 MB; the rest is other posts of the same author. The embed
/// reads only that comment's node and the post's name, text and URL, so the
/// read stops once a prefix yields the exact comment and the one story with the
/// post's id. Otherwise it reads to the end like a plain fetch.
struct EarlyComment<'a> {
    post_path: &'a str,
    comment_id: &'a str,
    scanner: JsonBlockScanner,
    tries_left: u8,
}

impl<'a> EarlyComment<'a> {
    /// Prefix parses before the read just runs to the end.
    const MAX_TRIES: u8 = 3;

    fn new(post_path: &'a str, comment_id: &'a str) -> Self {
        Self {
            post_path,
            comment_id,
            scanner: JsonBlockScanner::default(),
            tries_left: Self::MAX_TRIES,
        }
    }

    fn try_complete(&mut self, ctx: &ParserCtx, prefix: &[u8]) -> Option<ParsedPost> {
        if self.tries_left == 0 {
            return None;
        }
        let mut comment_streamed = false;
        self.scanner.drain_completed_blocks(prefix, |block| {
            comment_streamed |= contains_bytes(block, self.comment_id.as_bytes())
                && contains_bytes(block, b"preferred_body");
        });
        if !comment_streamed {
            return None;
        }
        self.tries_left -= 1;
        let html = String::from_utf8_lossy(prefix).into_owned();
        let url = ensure_absolute(self.post_path);
        let page = FetchedPage::from_html(url, html, self.post_path, true, false).ok()?;
        let node = find_comment_node(page.json_block_texts(), self.comment_id)
            .filter(|node| node_has_id(node, self.comment_id))?;
        let (parent, _) = parse_comment_parent(ctx, self.post_path, &page)?;
        parse_comment(ctx, self.post_path, node, Some(&parent)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::fixtures;
    use serde_json::json;

    fn comment_block() -> Value {
        json!({
            "comment_rendering_instance": {
                "comments": {
                    "edges": [
                        {"node": {
                            "id": "Y29tbWVudDo5OTlfMTEx",           // base64("comment:999_111")
                            "legacy_fbid": "111",
                            "author": {
                                "name": "Alice",
                                "id": "42",
                                "url": "https://www.facebook.com/alice.example",
                                "profile_picture_depth_0": {"uri": "https://img.example/alice.jpg"}
                            },
                            "preferred_body": {"text": "first!"},
                            "created_time": 1750000000,
                            "feedback": {"url": "https://www.facebook.com/x?comment_id=111"},
                            "reactors": {"count": 7}
                        }},
                        {"node": {
                            "id": "Y29tbWVudDo5OTlfMjIy",           // base64("comment:999_222")
                            "author": {
                                "name": "Bob",
                                "id": "43",
                                "url": "https://www.facebook.com/bob.example",
                                "profile_picture": {"uri": "https://img.example/bob.jpg"}
                            },
                            "preferred_body": {"text": "video reply"},
                            "created_time": 1750000100,
                            "attachments": [{"style_type_renderer": {"attachment": {"media": {
                                "videoDeliveryResponseFragment": {
                                    "videoDeliveryResponseResult": {
                                        "progressive_urls": [
                                            {"progressive_url": "https://video.fbcdn.net/c.mp4"}
                                        ]
                                    }
                                },
                                "preferred_thumbnail": {"image": {"uri": "https://img.fbcdn.net/t.jpg"}}
                            }}}}]
                        }}
                    ]
                }
            }
        })
    }

    #[test]
    fn b64_decodes_comment_ids() {
        assert_eq!(
            b64_decode_ascii("Y29tbWVudDo5OTlfMTEx").as_deref(),
            Some("comment:999_111")
        );
        assert_eq!(b64_decode_ascii("!!!"), None);
    }

    #[test]
    fn comment_id_in_reads_query() {
        assert_eq!(
            comment_id_in("reel/999?comment_id=111").as_deref(),
            Some("111")
        );
        assert_eq!(comment_id_in("reel/999"), None);
        assert_eq!(comment_id_in("reel/999?comment_id="), None);
    }

    #[test]
    fn finds_comment_by_legacy_fbid() {
        let blocks = vec![JsonBlockText::new(comment_block().to_string())];
        let node = find_comment_node(&blocks, "111").unwrap();
        assert_eq!(
            node.pointer("/preferred_body/text")
                .and_then(|v| v.as_str()),
            Some("first!")
        );
    }

    #[test]
    fn finds_comment_by_base64_id_when_no_legacy_fbid() {
        let blocks = vec![JsonBlockText::new(comment_block().to_string())];
        let node = find_comment_node(&blocks, "222").unwrap();
        assert_eq!(
            node.pointer("/preferred_body/text")
                .and_then(|v| v.as_str()),
            Some("video reply")
        );
    }

    #[test]
    fn missing_comment_returns_none() {
        let blocks = vec![JsonBlockText::new(comment_block().to_string())];
        assert!(find_comment_node(&blocks, "333").is_none());
    }

    #[test]
    fn extracts_parsed_post_fields_from_comment_node() {
        let blocks = vec![JsonBlockText::new(comment_block().to_string())];
        let node = find_comment_node(&blocks, "222").unwrap();
        let post = parsed_post_from_comment(node, "reel/999?comment_id=222", None).unwrap();

        assert_eq!(post.author_name, "Bob (💬)");
        assert_eq!(post.author_id.as_deref(), Some("43"));
        assert_eq!(post.author_handle.as_deref(), Some("bob.example"));
        assert_eq!(
            post.author_avatar_url.as_deref(),
            Some("https://img.example/bob.jpg")
        );
        assert_eq!(post.text, "video reply");
        assert_eq!(post.date, 1750000100);
        assert_eq!(
            post.video_links,
            vec!["https://video.fbcdn.net/c.mp4".to_string()]
        );
        assert_eq!(
            post.thumbnail.as_deref(),
            Some("https://img.fbcdn.net/t.jpg")
        );
        assert!(post.image_links.is_empty());
        assert_eq!(post.url, "https://www.facebook.com/reel/999?comment_id=222");
    }

    #[test]
    fn text_only_comment_uses_feedback_url_and_reactions() {
        let blocks = vec![JsonBlockText::new(comment_block().to_string())];
        let node = find_comment_node(&blocks, "111").unwrap();
        let post = parsed_post_from_comment(node, "reel/999?comment_id=111", None).unwrap();

        assert_eq!(post.author_name, "Alice (💬)");
        assert_eq!(post.text, "first!");
        assert_eq!(post.likes, "7");
        assert_eq!(post.url, "https://www.facebook.com/x?comment_id=111");
        assert!(post.video_links.is_empty());
    }

    #[test]
    fn comment_keeps_parent_post_as_context() {
        // Given
        let blocks = vec![JsonBlockText::new(comment_block().to_string())];
        let node = find_comment_node(&blocks, "111").unwrap();
        let parent = ParsedPost {
            author_name: "Parent Author".into(),
            author_id: None,
            author_handle: Some("parent.author".into()),
            author_avatar_url: None,
            context: None,
            text: "parent text".into(),
            allow_discord_markdown: true,
            image_links: Vec::new(),
            url: "https://www.facebook.com/groups/example/posts/999".into(),
            date: 1,
            likes: "1".into(),
            top_reaction_ids: Vec::new(),
            comments: "2".into(),
            shares: "3".into(),
            video_links: Vec::new(),
            thumbnail: None,
            photo_set: None,
        };

        // When
        let post =
            parsed_post_from_comment(node, "reel/999?comment_id=111", Some(&parent)).unwrap();

        // Then
        assert_eq!(post.text, "first!");
        assert_eq!(post.context.as_ref().unwrap().author_name, "Parent Author");
        assert_eq!(post.context.as_ref().unwrap().text, "parent text");
        assert_eq!(
            post.context.as_ref().unwrap().url,
            "https://www.facebook.com/groups/example/posts/999"
        );
    }

    const POST: &str = "tintucvtv24/posts/1430839855918548";

    fn script(block: &Value) -> String {
        let json = block.to_string();
        let len = json.len();
        format!(
            r#"<script type="application/json" data-content-len="{len}" data-sjs>{json}</script>"#
        )
    }

    /// Stream `blocks` after a real post page. Returns the block after which
    /// the read stopped, and what it stopped with.
    fn stream(comment_id: &str, blocks: &[Value]) -> Option<(usize, String)> {
        let ctx = fixtures::ctx();
        let path = format!("{POST}?comment_id={comment_id}");
        let mut early = EarlyComment::new(&path, comment_id);
        let mut body = include_str!("fixtures/page_post.html").to_owned();
        assert!(early.try_complete(&ctx, body.as_bytes()).is_none());
        blocks.iter().enumerate().find_map(|(index, block)| {
            let script = script(block);
            body.push_str(&script[..script.len() / 2]);
            assert!(early.try_complete(&ctx, body.as_bytes()).is_none());
            body.push_str(&script[script.len() / 2..]);
            early
                .try_complete(&ctx, body.as_bytes())
                .map(|post| (index, format!("{post:?}")))
        })
    }

    #[test]
    fn stops_at_the_comment_with_what_the_whole_page_gives() {
        let other = json!({"feed": "x".repeat(50_000)});
        let blocks = [other.clone(), comment_block(), other];
        let (stopped_after, early) = stream("111", &blocks).unwrap();
        assert_eq!(stopped_after, 1);

        let path = format!("{POST}?comment_id=111");
        let scripts: String = blocks.iter().map(script).collect();
        let html = include_str!("fixtures/page_post.html").to_owned() + &scripts;
        let page = fixtures::page(html, &path).unwrap();
        let node = find_comment_node(page.json_block_texts(), "111").unwrap();
        let parent = parse_fetched_post(&fixtures::ctx(), &path, &page).unwrap();
        let full = parse_comment(&fixtures::ctx(), &path, node, Some(&parent)).unwrap();
        assert_eq!(full.context.as_ref().unwrap().author_name, "VTV24");
        assert_eq!(early, format!("{full:?}"));
    }

    #[test]
    fn reads_on_when_only_a_reply_names_the_comment() {
        let reply = json!({"comments": {"edges": [{"node": {
            "legacy_fbid": "555",
            "author": {"name": "Carol", "id": "44"},
            "preferred_body": {"text": "a reply"},
            "feedback": {"url": "https://www.facebook.com/x?comment_id=111&reply_comment_id=555"}
        }}]}});
        assert!(stream("111", std::slice::from_ref(&reply)).is_none());
        assert!(stream("333", &[comment_block()]).is_none());
        // Prefix parses are bounded: past the limit it reads to the end.
        let mut blocks = vec![reply; usize::from(EarlyComment::MAX_TRIES)];
        blocks.push(comment_block());
        assert!(stream("111", &blocks).is_none());
    }

    #[test]
    fn reads_on_when_the_post_is_not_on_the_page() {
        let ctx = fixtures::ctx();
        let path = "reel/999?comment_id=111";
        let mut early = EarlyComment::new(path, "111");
        let body = script(&comment_block());
        assert!(early.try_complete(&ctx, body.as_bytes()).is_none());
    }
}
