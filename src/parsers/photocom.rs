use crate::error::{FacebedError, FacebedResult};
use crate::fetch::{get_json_blocks, FetchedPage};
use crate::jq;
use crate::parsers::util::{
    author_avatar_in_node, author_handle_in_node, author_id_in_node, human_format,
    top_reactions_from_feedback, val_str_at,
};
use crate::parsers::{single_photo, ParsedPost, ParserCtx};
use serde_json::Value;

pub(crate) async fn process(ctx: &ParserCtx, post_path: &str) -> FacebedResult<ParsedPost> {
    let page = ctx.fetcher.fetch(post_path).await?;
    parse_page(post_path, &page)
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

    let reactions_block = blocks
        .iter()
        .find(|bloc| jq::has(bloc, &["attached_comment", "unified_reactors"]));
    let (image, url) = reactions_block
        .and_then(attached_image_and_url)
        .ok_or_else(|| {
            FacebedError::parse_with(
                "Cannot process photocom (iau)",
                page.html.clone(),
                page.url.clone(),
            )
        })?;
    let reactions_count = reactions_block.and_then(reaction_count).ok_or_else(|| {
        FacebedError::parse_with(
            "Cannot process photocom (rc)",
            page.html.clone(),
            page.url.clone(),
        )
    })?;
    let top_reaction_ids = reactions_block
        .and_then(reaction_feedback)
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
        photo_set: None,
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

fn reaction_count(bloc: &Value) -> Option<i64> {
    jq::first(bloc, "unified_reactors")?.get("count")?.as_i64()
}

fn reaction_feedback(bloc: &Value) -> Option<&Value> {
    jq::first(bloc, "currMedia")
        .and_then(|media| media.get("attached_comment"))
        .and_then(|comment| comment.get("feedback"))
}

fn attached_image_and_url(bloc: &Value) -> Option<(String, String)> {
    let cur = jq::first(bloc, "currMedia")?;
    let image = val_str_at(cur.get("image")?, "uri")?.to_owned();
    let url = val_str_at(cur.get("attached_comment")?.get("feedback")?, "url")?.to_owned();
    Some((image, url))
}

#[cfg(test)]
mod tests {
    use super::{attached_image_and_url, get_content_node, reaction_count};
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

        assert_eq!(reaction_count(&blocks[1]), Some(5));
        let content = get_content_node(&blocks).unwrap();
        let owner = content.pointer("/data/owner").unwrap();
        assert_eq!(author_id_in_node(owner).as_deref(), Some("55"));
        assert_eq!(
            author_avatar_in_node(owner).as_deref(),
            Some("https://img.example/comment-owner.jpg")
        );
        assert_eq!(
            attached_image_and_url(&blocks[1]),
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
}
