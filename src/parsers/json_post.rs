use crate::error::{FacebedError, FacebedResult};
use crate::fetch::{
    check_or_raise, is_guest, FetchedPage, JsonBlockText, CANONICAL_LINK_SEL, OG_TITLE_SEL,
    OG_URL_SEL, PARTIAL_STREAM_DEADLINE, RESPONSE_DEADLINE,
};
use crate::jq::{self, Tree};
use crate::parsers::util::{
    contains_bytes, interaction_counts_with_reaction_ids, parse_timestamp, value_matches_id,
    JsonBlockScanner, Story,
};
use crate::parsers::{banned_post, ParsedPost, ParserCtx};
use crate::url_clean::{self, ensure_absolute};
use regex::Regex;
use serde_json::Value;
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

/// Cap on reading a post again after an empty shell. Healthy reads finish in
/// 1.3-2.7s.
const SHELL_RETRY_BUDGET: Duration = Duration::from_millis(3000);
/// Budget that must be left to read again: the cap, plus time to render and
/// for what a share link's caller already spent resolving it.
const SHELL_RETRY_MIN_REMAINING: Duration = Duration::from_millis(4000);

struct ParsedPostDraft {
    post: ParsedPost,
    unresolved_author_id: Option<String>,
}

/// Scrape and parse a post without running the optional `profile.php`
/// author-handle lookup yet. Returns `(post, unresolved_author_id)` so the
/// caller can run the lookup after the account race wins and in parallel
/// with the video size probe.
pub(crate) async fn process_draft(
    ctx: &ParserCtx,
    post_path: &str,
) -> FacebedResult<(ParsedPost, Option<String>)> {
    let post_id = extract_post_id(post_path);
    if let Some(mode) = post_id.as_deref().and_then(partial_fetch_mode) {
        let pid = post_id.as_deref().unwrap_or_default();
        let page = read_past_shell(post_path, || {
            let mut scanner = PostBlockScanner::default();
            ctx.fetcher
                .fetch_until(
                    post_path,
                    Some(PARTIAL_STREAM_DEADLINE),
                    move |bytes| match mode {
                        PartialFetchMode::PostId => scanner.found_match(bytes, pid),
                        PartialFetchMode::PermalinkNode => scanner.found_permalink_target(bytes),
                    },
                )
        })
        .await?;
        match parse_page(ctx, post_path, post_id.as_deref(), &page) {
            Ok(draft) => return Ok((draft.post, draft.unresolved_author_id)),
            Err(e) if page.is_partial() => {
                // Deadline-cut pages are prefixes of a gated-group
                // shell: Facebook slow-drips a page with no post data
                // at all, so the scanner never matched. Retrying the
                // full fetch would burn the rest of the Discord
                // budget re-reading the same shell — classify as
                // no-data instead of timing out.
                if page.was_cut_by_deadline() && !page_has_post_root(page.json_block_texts()) {
                    return Err(FacebedError::no_data(format!(
                        "facebook served a gated or throttled shell for {post_path} (cut)"
                    )));
                }
                tracing::warn!(path = %post_path, error = %e, "partial post parse failed; retrying full fetch");
            }
            Err(e) => return Err(e),
        }
    }

    let page = ctx.fetcher.fetch(post_path).await?;
    let draft = parse_page(ctx, post_path, post_id.as_deref(), &page)?;
    Ok((draft.post, draft.unresolved_author_id))
}

/// Read a post, once more if Facebook answered a guest with an empty shell of a
/// public one. It does so at random; the same URL usually works a moment later.
/// A second read that fails or is slow leaves the first page's error. An account
/// that gets the shell probably has a dead cookie. A second read that worked would
/// count it as healthy, so its first page fails and the next account is tried.
async fn read_past_shell<F, Fut>(post_path: &str, read: F) -> FacebedResult<FetchedPage>
where
    F: Fn() -> Fut,
    Fut: Future<Output = FacebedResult<FetchedPage>>,
{
    // Scoped: a parsed page is not `Send`, so it cannot live across the second read.
    let first_error = {
        let page = read().await?;
        let checked = check_or_raise(&page, post_path);
        let in_time = RESPONSE_DEADLINE
            .try_with(|deadline| {
                Instant::now() + SHELL_RETRY_MIN_REMAINING <= Instant::from_std(*deadline)
            })
            .unwrap_or(true);
        if !is_guest() || !in_time || !is_public_shell(post_path, &page) {
            return checked.map(|()| page);
        }
        checked.err().unwrap_or_else(|| empty_shell(post_path))
    };
    tracing::info!(path = %post_path, "empty shell of a public post; reading it again");
    match tokio::time::timeout(SHELL_RETRY_BUDGET, read()).await {
        Ok(Ok(page)) => check_or_raise(&page, post_path).map(|()| page),
        _ => Err(first_error),
    }
}

fn empty_shell(post_path: &str) -> FacebedError {
    FacebedError::no_data(format!("facebook served an empty shell for {post_path}"))
}

/// True for a page read to its end whose head names a post that its body does
/// not carry. Group posts are left out: a gated group's page may name the post
/// too, and there a second read would only delay the error.
fn is_public_shell(post_path: &str, page: &FetchedPage) -> bool {
    if page.is_partial() || is_group_post_path(post_path) {
        return false;
    }
    let head = |selector| {
        page.document()
            .select(selector)
            .next()
            .and_then(|tag| tag.value().attr("content"))
    };
    head(&OG_TITLE_SEL).is_some_and(|title| !title.is_empty())
        && head(&OG_URL_SEL)
            .and_then(canonical_story_post_id)
            .is_some()
        && !page_has_post_root(page.json_block_texts())
}

pub(crate) fn parse_fetched_post(
    ctx: &ParserCtx,
    post_path: &str,
    page: &FetchedPage,
) -> FacebedResult<ParsedPost> {
    let post_id = extract_post_id(post_path);
    parse_page(ctx, post_path, post_id.as_deref(), page).map(|draft| draft.post)
}

/// The post a comment link hangs off, read from that link's own page, in the
/// shape [`process_draft`] returns. `None` unless exactly one story on the page
/// carries the post's id: any other match depends on which blocks the page
/// holds, so another read of the post could pick a different story.
pub fn parse_comment_parent(
    ctx: &ParserCtx,
    post_path: &str,
    page: &FetchedPage,
) -> Option<(ParsedPost, Option<String>)> {
    let post_id = extract_post_id(post_path)?;
    let canonical_post_id = canonical_page_post_id(page.document());
    let mut stories = posts_with_id(
        page.json_block_texts(),
        &post_id,
        canonical_post_id.as_deref(),
    );
    if stories.next().is_none() || stories.next().is_some() {
        return None;
    }
    let draft = parse_page(ctx, post_path, Some(&post_id), page).ok()?;
    Some((draft.post, draft.unresolved_author_id))
}

fn parse_page(
    ctx: &ParserCtx,
    post_path: &str,
    post_id: Option<&str>,
    page: &FetchedPage,
) -> FacebedResult<ParsedPostDraft> {
    let html = page.document();
    let blocks = page.json_block_texts();
    let canonical_post_id = canonical_page_post_id(html);
    let Some(post_json) = get_post_json_for_page(blocks, post_id, canonical_post_id.as_deref())
    else {
        // Zero recognizable post roots anywhere → Facebook served an empty
        // hydration shell (gated group, throttled variant). No data, not a
        // parser bug — don't page the webhook with 5 MB of shell HTML.
        if !page_has_post_root(blocks) {
            return Err(empty_shell(post_path));
        }
        return Err(FacebedError::parse_with(
            "cannot find post json",
            page.html.clone(),
            page.url.clone(),
        ));
    };
    let root = get_root_node(post_json).ok_or_else(|| {
        FacebedError::parse_with("Cannot process post", page.html.clone(), page.url.clone())
    })?;
    let story_json = root.pointer("/content/story").ok_or_else(|| {
        FacebedError::parse_with("missing content.story", page.html.clone(), page.url.clone())
    })?;
    let interaction_ids =
        interaction_identity_candidates(post_id, canonical_post_id.as_deref(), story_json);
    let interaction_refs = interaction_ids
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let (likes, cmts, shares, top_reaction_ids) =
        interaction_counts_with_reaction_ids(root, &interaction_refs)?;

    let post_date = root
        .pointer("/context_layout/story/comet_sections/metadata")
        .and_then(|m| jq::first(m, "creation_time"))
        .and_then(parse_timestamp)
        .unwrap_or(0);

    let story = Story::from_json(story_json)?;

    let post_url = if story.url.is_empty() {
        ensure_absolute(post_path)
    } else {
        story.url.clone()
    };
    let post_content = story.text.trim().to_owned();
    let group_handle = group_handle_from_post_path(post_path).map(str::to_owned);
    let embedded_handle = story.author_handle.clone();
    let unresolved_author_id = embedded_handle
        .is_none()
        .then(|| story.author_id.clone())
        .filter(|author_id| !author_id.is_empty());
    let author_handle = embedded_handle.or(group_handle);

    if ctx.is_banned(&story.author_id) {
        return Ok(ParsedPostDraft {
            post: banned_post(&post_url),
            unresolved_author_id: None,
        });
    }

    let thumbnail = crate::parsers::util::thumbnail_in_node(story_json);
    let context = story.context();

    Ok(ParsedPostDraft {
        post: ParsedPost {
            author_name: story.author_name,
            author_id: (!story.author_id.is_empty()).then_some(story.author_id),
            author_handle,
            author_avatar_url: story.author_avatar_url,
            context,
            text: post_content,
            allow_discord_markdown: is_group_post_path(post_path),
            image_links: story.image_links,
            url: post_url,
            date: post_date,
            likes,
            top_reaction_ids,
            comments: cmts,
            shares,
            video_links: story.video_links,
            thumbnail,
            photo_set: story.photo_set,
        },
        unresolved_author_id,
    })
}

fn interaction_identity_candidates(
    post_id: Option<&str>,
    canonical_post_id: Option<&str>,
    story_json: &Value,
) -> Vec<String> {
    let mut ids = Vec::new();
    for id in [post_id, canonical_post_id]
        .into_iter()
        .flatten()
        .filter(|id| !id.is_empty())
    {
        if !ids.iter().any(|candidate| candidate == id) {
            ids.push(id.to_owned());
        }
    }
    if let Some(id) = story_json
        .get("post_id")
        .map(crate::parsers::util::val_str)
        .filter(|id| !id.is_empty())
    {
        if !ids.iter().any(|candidate| candidate == &id) {
            ids.push(id);
        }
    }
    ids
}

/// Select the requested story using its URL ID or Facebook's page-canonical post ID.
#[cfg(test)]
fn get_post_json<'a>(blocks: &'a [JsonBlockText], post_id: Option<&str>) -> Option<&'a Value> {
    get_post_json_for_page(blocks, post_id, None)
}

fn get_post_json_for_page<'a>(
    blocks: &'a [JsonBlockText],
    post_id: Option<&str>,
    canonical_post_id: Option<&str>,
) -> Option<&'a Value> {
    // First pass: id-aware match.
    if let Some(pid) = post_id {
        if let Some(bloc) = posts_with_id(blocks, pid, canonical_post_id).next() {
            return Some(bloc);
        }

        // Structural fallback: pfbid-style permalinks carry a URL-local pfbid
        // token that differs from the one in the request, so no story block ever
        // contains the request id verbatim (the token appears once, inside a
        // route config). The permalink target always lives in `data.node_v2` —
        // bind to it instead.
        for block in blocks {
            let Some(bloc) = block.holding("node_v2") else {
                continue;
            };
            let Some(data) = jq::first(bloc, "data") else {
                continue;
            };
            let is_permalink_target = data
                .get("node_v2")
                .and_then(|nv2| nv2.pointer("/comet_sections/content/story"))
                .is_some();
            if is_permalink_target {
                return Some(bloc);
            }
        }
        return None;
    }

    // No id available (very old paths) — fall back to first reaction block.
    for block in blocks {
        if !block.text.contains("i18n_reaction_count") {
            continue;
        }
        let Some(bloc) = block.json() else {
            continue;
        };
        if jq::has(bloc, &["i18n_reaction_count"]) {
            return Some(bloc);
        }
    }
    None
}

/// Blocks whose story carries the requested or the page-canonical post ID.
fn posts_with_id<'a: 'b, 'b>(
    blocks: &'a [JsonBlockText],
    post_id: &'b str,
    canonical_post_id: Option<&'b str>,
) -> impl Iterator<Item = &'a Value> + 'b {
    let ids = move || std::iter::once(post_id).chain(canonical_post_id);
    blocks
        .iter()
        .filter(move |block| ids().any(|id| block.text.contains(id)))
        .filter_map(JsonBlockText::json)
        .filter(move |bloc| {
            get_root_node(bloc)
                .and_then(|root| root.pointer("/content/story"))
                .is_some_and(|story| ids().any(|id| story_matches_post_id(story, id)))
        })
}

fn story_matches_post_id(story: &Value, post_id: &str) -> bool {
    story
        .get("post_id")
        .is_some_and(|value| value_matches_id(value, post_id))
        || story
            .get("wwwURL")
            .and_then(Value::as_str)
            .and_then(canonical_story_post_id)
            .as_deref()
            == Some(post_id)
}

fn canonical_page_post_id(html: &scraper::Html) -> Option<String> {
    [(&*CANONICAL_LINK_SEL, "href"), (&*OG_URL_SEL, "content")]
        .into_iter()
        .find_map(|(selector, attribute)| {
            html.select(selector)
                .next()
                .and_then(|element| element.value().attr(attribute))
                .and_then(canonical_story_post_id)
        })
}

#[cfg(test)]
fn should_try_partial_fetch(post_id: Option<&str>) -> bool {
    post_id.is_some_and(|pid| partial_fetch_mode(pid).is_some())
}

/// How the incremental scanner decides the downloaded prefix is sufficient.
/// Numeric ids stop on the post's own engagement block; pfbid tokens never
/// appear verbatim in the story block (URL-local token), so stop on the
/// permalink target (`node_v2`) block instead.
#[derive(Clone, Copy)]
enum PartialFetchMode {
    PostId,
    PermalinkNode,
}

fn partial_fetch_mode(post_id: &str) -> Option<PartialFetchMode> {
    if post_id.chars().all(|c| c.is_ascii_digit()) {
        Some(PartialFetchMode::PostId)
    } else if post_id.starts_with("pfbid") {
        Some(PartialFetchMode::PermalinkNode)
    } else {
        None
    }
}

/// Incremental, forward-only scanner for the partial-fetch stop condition.
/// Returns `true` once a completed JSON script block has been seen whose body
/// contains the requested `post_id` together with an engagement binder —
/// `i18n_reaction_count` or `subscription_target_id`. Group permalink pages
/// often carry numeric `reaction_count` instead of the i18n string, and the
/// post's own feedback renderer binds via `subscription_target_id`.
///
/// Block-buffering machinery lives in [`JsonBlockScanner`]; this type only
/// supplies the stop predicates.
#[derive(Default)]
struct PostBlockScanner {
    core: JsonBlockScanner,
}

impl PostBlockScanner {
    fn found_match(&mut self, html: &[u8], post_id: &str) -> bool {
        self.core.scan_completed_blocks(html, |block| {
            contains_bytes(block, post_id.as_bytes())
                && (contains_bytes(block, b"i18n_reaction_count")
                    || contains_bytes(block, b"subscription_target_id"))
        })
    }

    /// Stop condition for pfbid permalinks: the permalink target block
    /// (`data.node_v2` + `comet_sections`) has arrived.
    fn found_permalink_target(&mut self, html: &[u8]) -> bool {
        self.core.scan_completed_blocks(html, |block| {
            contains_bytes(block, b"node_v2") && contains_bytes(block, b"comet_sections")
        })
    }
}

static POST_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)
        /posts/(?:[^/?]+/)?([A-Za-z0-9]+)
        | /permalink/([A-Za-z0-9]+)
        | [?&]story_fbid=([A-Za-z0-9]+)
        | [?&]multi_permalinks=([A-Za-z0-9]+)
        | /videos/(?:[^/?]+/)?([A-Za-z0-9]+)
        | /reel/([A-Za-z0-9]+)
        ",
    )
    .unwrap()
});

fn extract_post_id(post_path: &str) -> Option<String> {
    POST_ID_RE
        .captures(post_path)?
        .iter()
        .skip(1)
        .find_map(|m| m.map(|x| x.as_str().to_owned()))
}

fn canonical_story_post_id(story_url: &str) -> Option<String> {
    if story_url.trim() != story_url || story_url.contains('\\') {
        return None;
    }
    let parsed = Url::parse(story_url).ok()?;
    let host = parsed.host_str()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !url_clean::is_facebook_page_host(host)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return None;
    }

    let identity_queries = parsed
        .query_pairs()
        .filter(|(key, _)| matches!(key.as_ref(), "story_fbid" | "multi_permalinks"))
        .collect::<Vec<_>>();

    let path = parsed.path().strip_prefix('/')?;
    let path = path.strip_suffix('/').unwrap_or(path);
    if path.is_empty() {
        return None;
    }
    let segments = path.split('/').collect::<Vec<_>>();
    if segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }
    let path_id = match segments.as_slice() {
        ["groups", _, "posts", id] | ["groups", _, "permalink", id] => Some(*id),
        [owner, "posts", id] if *owner != "groups" => Some(*id),
        [owner, "posts", _, id] if *owner != "groups" => Some(*id),
        ["permalink", id] => Some(*id),
        _ => None,
    };
    if let Some(id) = path_id {
        if !identity_queries.is_empty() {
            return None;
        }
        return valid_post_id(id).then(|| id.to_owned());
    }

    let query_key = if matches!(segments.as_slice(), ["story.php"] | ["permalink.php"]) {
        "story_fbid"
    } else if matches!(segments.as_slice(), ["groups", _]) {
        "multi_permalinks"
    } else {
        return None;
    };

    let [(key, id)] = identity_queries.as_slice() else {
        return None;
    };
    if key.as_ref() != query_key || !valid_post_id(id) {
        return None;
    }
    Some(id.to_string())
}

fn valid_post_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric())
}

fn is_group_post_path(post_path: &str) -> bool {
    post_path.trim_start_matches('/').starts_with("groups/")
}

fn group_handle_from_post_path(post_path: &str) -> Option<&str> {
    let mut segments = post_path
        .split('?')
        .next()?
        .trim_start_matches('/')
        .split('/');
    match (segments.next(), segments.next()) {
        (Some("groups"), Some(handle)) if !handle.is_empty() => Some(handle),
        _ => None,
    }
}

/// True when at least one JSON block carries a shape `get_root_node`
/// recognizes. Used to tell "Facebook served an empty shell" (no data) apart
/// from "Facebook served the post but we failed to match it" (parser bug).
fn page_has_post_root(blocks: &[JsonBlockText]) -> bool {
    blocks.iter().any(|bloc| get_root_node(bloc).is_some())
}

fn get_root_node(post_json: &impl Tree) -> Option<&Value> {
    // Every root below is one of these; nearly every block has a `data`.
    let post_json = post_json
        .holding("comet_sections")
        .or_else(|| post_json.holding("comet_ufi_summary_and_actions_renderer"))?;
    // normal: data has comet_ufi_summary..., node_v2 or node
    let data = jq::first(post_json, "data")?;
    if data.get("comet_ufi_summary_and_actions_renderer").is_some() {
        return Some(data);
    }
    if let Some(nv2) = data.get("node_v2") {
        if let Some(cs) = nv2.get("comet_sections") {
            return Some(cs);
        }
    }
    if let Some(n) = data.get("node") {
        if let Some(cs) = n.get("comet_sections") {
            return Some(cs);
        }
    }

    // group post
    let hoisted = jq::first(post_json, "group_hoisted_feed")?;
    let cs = jq::first(hoisted, "comet_sections")?;
    Some(cs)
}

#[cfg(test)]
mod tests {
    use super::{
        canonical_page_post_id, extract_post_id, get_post_json, get_post_json_for_page,
        get_root_node, group_handle_from_post_path, interaction_identity_candidates,
        is_group_post_path, page_has_post_root, parse_comment_parent, read_past_shell,
        should_try_partial_fetch, PostBlockScanner,
    };
    use crate::error::{FacebedError, FacebedResult};
    use crate::fetch::{FetchedPage, JsonBlockText, ACCOUNT_OVERRIDE, RESPONSE_DEADLINE};
    use crate::parsers::fixtures;
    use scraper::Html;
    use serde_json::json;
    use std::cell::Cell;
    use std::time::Duration;
    use tokio::time::Instant;

    const PAGE_POST: &str =
        "tintucvtv24/posts/pfbid0ugtJjQkwRG3twcscqFMkNieT8KdwBAtnXDX7QRpPCmmyUaaZirgEnVQ34WeFPWDBl";
    const SHELL_HTML: &str = include_str!("fixtures/post_shell.html");
    const POST_HTML: &str = include_str!("fixtures/page_post.html");
    /// What a shell without the tags that name a public post looks like.
    const NAMELESS_SHELL_HTML: &str = "<html><head><title>Facebook</title></head></html>";

    enum Read {
        Page(&'static str),
        RateLimited,
        Hangs,
    }

    /// Run `read_past_shell` over scripted reads of 500ms each with `budget`
    /// left. Returns whether it got the post, the read count and the time taken.
    async fn read_script(
        account: Option<usize>,
        path: &str,
        budget: Duration,
        script: &[Read],
    ) -> (FacebedResult<bool>, usize, Duration) {
        let reads = Cell::new(0);
        let started = Instant::now();
        let result = RESPONSE_DEADLINE
            .scope(
                (started + budget).into_std(),
                ACCOUNT_OVERRIDE.scope(
                    account,
                    read_past_shell(path, || {
                        let read = &script[reads.replace(reads.get() + 1)];
                        async move {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            let html = match read {
                                Read::Page(html) => (*html).to_owned(),
                                Read::RateLimited => return Err(FacebedError::rate_limited(None)),
                                Read::Hangs => std::future::pending().await,
                            };
                            Ok(FetchedPage::parse(
                                path.to_owned(),
                                html,
                                path,
                                false,
                                false,
                            ))
                        }
                    }),
                ),
            )
            .await;
        (
            result.map(|page| page_has_post_root(page.json_block_texts())),
            reads.get(),
            started.elapsed(),
        )
    }

    const FULL_BUDGET: Duration = Duration::from_millis(8500);

    #[tokio::test(start_paused = true)]
    async fn public_shell_is_read_again() {
        let script = [Read::Page(SHELL_HTML), Read::Page(POST_HTML)];
        let (result, reads, _) = read_script(None, PAGE_POST, FULL_BUDGET, &script).await;
        assert!(result.unwrap());
        assert_eq!(reads, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn shell_counts_against_an_account_at_once() {
        let script = [Read::Page(SHELL_HTML)];
        let (result, reads, _) = read_script(Some(0), PAGE_POST, FULL_BUDGET, &script).await;
        assert!(matches!(result, Err(FacebedError::LoginWall(_))));
        assert_eq!(reads, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_second_read_keeps_the_shell_error() {
        for (second, max_ms) in [
            (Read::Page(SHELL_HTML), 1000),
            (Read::RateLimited, 1000),
            (Read::Hangs, 3500),
        ] {
            let script = [Read::Page(SHELL_HTML), second];
            let (result, reads, took) = read_script(None, PAGE_POST, FULL_BUDGET, &script).await;
            assert!(matches!(result, Err(FacebedError::LoginWall(_))));
            assert_eq!(reads, 2);
            assert!(took <= Duration::from_millis(max_ms + 10), "{took:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_shell_of_a_named_page_post_is_read_again_and_only_in_time() {
        for (path, budget_ms, html) in [
            (PAGE_POST, 8500, POST_HTML),
            (PAGE_POST, 8500, NAMELESS_SHELL_HTML),
            ("groups/1/posts/2/", 8500, SHELL_HTML),
            (PAGE_POST, 4400, SHELL_HTML),
        ] {
            let budget = Duration::from_millis(budget_ms);
            let (_, reads, _) = read_script(None, path, budget, &[Read::Page(html)]).await;
            assert_eq!(reads, 1, "{path} {budget_ms}");
        }
    }

    fn post_block(story_url: &str, marker: &str) -> JsonBlockText {
        JsonBlockText::new(
            json!({
                "i18n_reaction_count": "1",
                "data": {
                    "comet_ufi_summary_and_actions_renderer": {},
                    "content": { "story": {
                        "wwwURL": story_url,
                        "actors": [{"id": marker, "name": marker}],
                        "message": {"text": marker}
                    }}
                }
            })
            .to_string(),
        )
    }

    #[test]
    fn pfbid_permalink_falls_back_to_node_v2_target() {
        // The request pfbid appears only inside a route config (no story), and
        // the permalink story block carries a different URL-local pfbid token
        // plus a numeric post id — exactly what FB serves for 615… accounts.
        let route = JsonBlockText::new(json!({
                "require": [
                    {
                        "__bbox": {
                            "result": {
                                "data": {
                                    "url": "/permalink.php?story_fbid=pfbidREQUESTED&id=61577214045434"
                                }
                            }
                        }
                    }
                ]
            })
            .to_string());
        let target = JsonBlockText::new(json!({
                "require": [
                    {
                        "__bbox": {
                            "result": {
                                "data": {
                                    "node_v2": {
                                        "comet_sections": {
                                            "content": {
                                                "story": {
                                                    "post_id": "122180490014907134",
                                                    "wwwURL": "https://www.facebook.com/permalink.php?story_fbid=pfbidDIFFERENT&id=61577214045434",
                                                    "message": {"text": "hello"}
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                ]
            })
            .to_string());
        let blocks = vec![route, target];

        let got = get_post_json(&blocks, Some("pfbidREQUESTED"));
        let story = got
            .as_ref()
            .and_then(|bloc| get_root_node(bloc))
            .and_then(|root| root.pointer("/content/story"));
        assert_eq!(
            story
                .and_then(|s| s.get("post_id"))
                .and_then(|v| v.as_str()),
            Some("122180490014907134")
        );
    }

    #[test]
    fn hydration_shell_has_no_post_root() {
        let shell = JsonBlockText::new(
            json!({"require": [{"__bbox": {"result": {"data": {
                "viewer": {"news_feed": {"edges": []}}
            }}}}]})
            .to_string(),
        );
        assert!(!page_has_post_root(&[shell]));

        let post = post_block("https://www.facebook.com/foo/posts/123", "x");
        assert!(page_has_post_root(&[post]));
    }

    #[test]
    fn pfbid_canonical_rewrite_without_exact_id_fails_closed() {
        let mut unrelated = post_block(
            "https://www.facebook.com/quata.pham/posts/pfbidUNRELATED",
            "unrelated",
        );
        let mut unrelated_json: serde_json::Value = serde_json::from_str(&unrelated.text).unwrap();
        unrelated_json["data"]["content"]["story"]["request_id"] = json!("pfbidREQUESTED");
        unrelated.text = unrelated_json.to_string();
        let blocks = vec![
            unrelated,
            post_block(
                "https://www.facebook.com/dantech0xff/posts/pfbidCANONICAL",
                "target",
            ),
        ];

        assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
    }

    #[test]
    fn pfbid_rewrite_accepts_story_proven_by_page_canonical_post_id() {
        // Given
        let mut target = post_block(
            "https://www.facebook.com/dantech0xff/posts/pfbidCANONICAL",
            "target",
        );
        let mut target_json: serde_json::Value = serde_json::from_str(&target.text).unwrap();
        target_json["data"]["content"]["story"]["post_id"] = json!("28131981629721302");
        target.text = target_json.to_string();
        let blocks = vec![
            post_block(
                "https://www.facebook.com/quata.pham/posts/pfbidUNRELATED",
                "unrelated",
            ),
            target,
        ];

        // When
        let selected =
            get_post_json_for_page(&blocks, Some("pfbidREQUESTED"), Some("28131981629721302"))
                .unwrap();

        // Then
        assert_eq!(
            get_root_node(selected)
                .and_then(|root| root.pointer("/content/story/post_id"))
                .and_then(|id| id.as_str()),
            Some("28131981629721302")
        );
    }

    #[test]
    fn page_canonical_post_id_extracts_slugged_numeric_permalink() {
        // Given
        let html = Html::parse_document(
            r#"<meta property="og:url" content="https://www.facebook.com/volecong/posts/summer-trip/28131981629721302/">"#,
        );

        // When / Then
        assert_eq!(
            canonical_page_post_id(&html).as_deref(),
            Some("28131981629721302")
        );
    }

    #[test]
    fn pfbid_rewrite_rejects_ambiguous_stories_from_requested_owner() {
        let blocks = vec![
            post_block(
                "https://www.facebook.com/dantech0xff/posts/pfbidFIRST",
                "first",
            ),
            post_block(
                "https://www.facebook.com/dantech0xff/posts/pfbidSECOND",
                "second",
            ),
        ];

        assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
    }

    #[test]
    fn pfbid_exact_match_ignores_requested_id_in_unrelated_story_query() {
        let blocks = vec![
            post_block(
                "https://www.facebook.com/quata.pham/posts/pfbidUNRELATED?next=pfbidREQUESTED",
                "unrelated",
            ),
            post_block(
                "https://www.facebook.com/dantech0xff/posts/pfbidREQUESTED",
                "target",
            ),
        ];

        let selected = get_post_json(&blocks, Some("pfbidREQUESTED")).unwrap();

        assert_eq!(
            get_root_node(selected)
                .and_then(|root| root.pointer("/content/story/wwwURL"))
                .and_then(|url| url.as_str()),
            Some("https://www.facebook.com/dantech0xff/posts/pfbidREQUESTED")
        );
    }

    #[test]
    fn exact_id_match_accepts_structured_reaction_count_without_i18n_label() {
        // Given
        let mut target = post_block(
            "https://www.facebook.com/lazzyrabbii/posts/pfbidREQUESTED",
            "target",
        );
        let mut target_json: serde_json::Value = serde_json::from_str(&target.text).unwrap();
        target_json
            .as_object_mut()
            .unwrap()
            .remove("i18n_reaction_count");
        target_json["data"]["comet_ufi_summary_and_actions_renderer"]["feedback"] = json!({"adaptive_ufi_action_renderers": [{
            "feedback": {"reaction_count": {"count": 0}}
        }]});
        target.text = target_json.to_string();

        // When
        let blocks = [target];
        let selected = get_post_json(&blocks, Some("pfbidREQUESTED"));

        // Then
        assert!(
            selected.is_some(),
            "exact story identity should not require an i18n reaction label"
        );
    }

    #[test]
    fn canonical_rewrite_carries_all_focal_feedback_ids() {
        let story = json!({"post_id": "28131981629721302"});
        let ids = interaction_identity_candidates(
            Some("pfbidREQUESTED"),
            Some("28131981629721302"),
            &story,
        );

        assert_eq!(ids, vec!["pfbidREQUESTED", "28131981629721302"]);
    }

    #[test]
    fn numeric_id_match_ignores_requested_id_in_unrelated_story_data() {
        let mut unrelated =
            post_block("https://www.facebook.com/quata.pham/posts/999", "unrelated");
        let mut unrelated_json: serde_json::Value = serde_json::from_str(&unrelated.text).unwrap();
        unrelated_json["data"]["content"]["story"]["request_id"] = json!("123");
        unrelated.text = unrelated_json.to_string();
        let blocks = vec![
            unrelated,
            post_block("https://www.facebook.com/dantech0xff/posts/123", "target"),
        ];

        let selected = get_post_json(&blocks, Some("123")).unwrap();

        assert_eq!(
            get_root_node(selected)
                .and_then(|root| root.pointer("/content/story/wwwURL"))
                .and_then(|url| url.as_str()),
            Some("https://www.facebook.com/dantech0xff/posts/123")
        );
    }

    #[test]
    fn pfbid_rewrite_rejects_matching_owner_from_non_facebook_host() {
        let blocks = vec![post_block(
            "https://example.com/dantech0xff/posts/pfbidCANONICAL",
            "external",
        )];

        assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
    }

    #[test]
    fn pfbid_exact_match_rejects_non_facebook_story_url() {
        let blocks = vec![post_block(
            "https://example.com/dantech0xff/posts/pfbidREQUESTED",
            "external",
        )];

        assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
    }

    #[test]
    fn pfbid_exact_match_ignores_requested_path_inside_unrelated_query() {
        let blocks = vec![post_block(
            "https://www.facebook.com/somewhere?next=/posts/pfbidREQUESTED",
            "unrelated",
        )];

        assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
    }

    #[test]
    fn pfbid_exact_match_rejects_story_fbid_on_unrelated_path() {
        let blocks = vec![post_block(
            "https://www.facebook.com/somewhere?story_fbid=pfbidREQUESTED",
            "unrelated",
        )];

        assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
    }

    #[test]
    fn pfbid_exact_match_rejects_protocol_relative_external_url() {
        let blocks = vec![post_block("//example.com/posts/pfbidREQUESTED", "external")];

        assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
    }

    #[test]
    fn pfbid_exact_match_accepts_story_php_identity_query() {
        let blocks = vec![post_block(
            "https://www.facebook.com/story.php?story_fbid=pfbidREQUESTED&id=123",
            "target",
        )];

        assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_some());
    }

    #[test]
    fn numeric_exact_match_accepts_group_multi_permalink_identity_query() {
        let blocks = vec![post_block(
            "https://www.facebook.com/groups/123/?multi_permalinks=456",
            "target",
        )];

        assert!(get_post_json(&blocks, Some("456")).is_some());
    }

    #[test]
    fn pfbid_exact_match_rejects_ambiguous_identity_path() {
        let blocks = vec![post_block(
            "https://www.facebook.com/owner/posts/slug/pfbidREQUESTED/permalink/pfbidOTHER",
            "ambiguous",
        )];

        assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
    }

    #[test]
    fn pfbid_exact_match_rejects_empty_path_segments() {
        for story_url in [
            "https://www.facebook.com/owner//posts/pfbidREQUESTED",
            "https://www.facebook.com//owner/posts/pfbidREQUESTED",
        ] {
            let blocks = vec![post_block(story_url, "malformed")];

            assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
        }
    }

    #[test]
    fn pfbid_exact_match_rejects_conflicting_identity_query() {
        let blocks = vec![post_block(
            "https://www.facebook.com/owner/posts/pfbidREQUESTED?story_fbid=pfbidOTHER",
            "ambiguous",
        )];

        assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
    }

    #[test]
    fn pfbid_exact_match_rejects_noncanonical_url_syntax() {
        for story_url in [
            "https://www.facebook.com:444/owner/posts/pfbidREQUESTED",
            "https://www.facebook.com/owner\\posts\\pfbidREQUESTED",
        ] {
            let blocks = vec![post_block(story_url, "noncanonical")];

            assert!(get_post_json(&blocks, Some("pfbidREQUESTED")).is_none());
        }
    }

    #[test]
    fn extracts_numeric_post_id() {
        assert_eq!(
            extract_post_id("groups/ThinkPadViet/posts/2532721970496550/"),
            Some("2532721970496550".into())
        );
    }

    #[test]
    fn detects_group_post_path() {
        assert!(is_group_post_path(
            "groups/sportsbook6vn/posts/1372570601398684/"
        ));
        assert!(is_group_post_path(
            "/groups/sportsbook6vn/posts/1372570601398684/"
        ));
        assert!(!is_group_post_path("some.page/posts/1372570601398684/"));
    }

    #[test]
    fn group_handle_uses_group_vanity_segment() {
        // Given / When / Then
        assert_eq!(
            group_handle_from_post_path("groups/cuongsac/permalink/1440980791332233/"),
            Some("cuongsac")
        );
        assert_eq!(group_handle_from_post_path("some.page/posts/123"), None);
    }

    #[test]
    fn extracts_slugged_page_post_id() {
        assert_eq!(
            extract_post_id("thongtinchinhphu/posts/-some-long-slug-/1458346319663477/"),
            Some("1458346319663477".into())
        );
    }

    #[test]
    fn extracts_pfbid_post_id() {
        assert_eq!(
            extract_post_id("clark.leonard1406/posts/pfbid02XkxJdpbABcHdqmcA1Je8rNNYXVpt5QELruUEnrii5iU1fVGmt8qZECEcoHsbSDiBl"),
            Some("pfbid02XkxJdpbABcHdqmcA1Je8rNNYXVpt5QELruUEnrii5iU1fVGmt8qZECEcoHsbSDiBl".into())
        );
    }

    #[test]
    fn extracts_query_post_ids() {
        assert_eq!(
            extract_post_id("groups/1030569618932119/?multi_permalinks=1349761413679603&x=1"),
            Some("1349761413679603".into())
        );
        assert_eq!(
            extract_post_id("story.php?story_fbid=pfbid02abc&id=123"),
            Some("pfbid02abc".into())
        );
    }

    #[test]
    fn partial_fetch_for_numeric_and_pfbid_posts_only() {
        assert!(should_try_partial_fetch(Some("123")));
        // pfbid tokens now stop on the node_v2 permalink-target block.
        assert!(should_try_partial_fetch(Some("pfbid02abc")));
        assert!(!should_try_partial_fetch(Some("vanity123")));
        assert!(!should_try_partial_fetch(None));
    }

    #[test]
    fn matching_post_block_requires_completed_script() {
        let open = r#"<script type="application/json" data-content-len="42" data-sjs>"#;
        let body = r#"{"i18n_reaction_count":"1K","id":"123"}"#;

        let mut scanner = PostBlockScanner::default();
        assert!(!scanner.found_match(format!("{open}{body}").as_bytes(), "123"));

        let mut scanner = PostBlockScanner::default();
        assert!(scanner.found_match(
            format!("{open}{body}</script><div>later</div>").as_bytes(),
            "123"
        ));

        let mut scanner = PostBlockScanner::default();
        assert!(!scanner.found_match(format!("{open}{body}</script>").as_bytes(), "456"));
    }

    #[test]
    fn scanner_matches_on_subscription_target_id_without_i18n() {
        let open = r#"<script type="application/json" data-content-len="42" data-sjs>"#;
        let body = r#"{"feedback":{"subscription_target_id":"123","adaptive_ufi_action_renderers":[{"reaction_count":{"count":7}}]}}"#;

        let mut scanner = PostBlockScanner::default();
        assert!(scanner.found_match(format!("{open}{body}</script>").as_bytes(), "123"));

        // subscription_target_id for a different post must not fire.
        let mut scanner = PostBlockScanner::default();
        assert!(!scanner.found_match(format!("{open}{body}</script>").as_bytes(), "456"));
    }

    #[test]
    fn scanner_matches_permalink_target_block_for_pfbid_mode() {
        let open = r#"<script type="application/json" data-content-len="42" data-sjs>"#;
        let route = r#"{"data":{"url":"/permalink.php?story_fbid=pfbidREQ&id=615"}}"#;
        let target =
            r#"{"data":{"node_v2":{"comet_sections":{"content":{"story":{"post_id":"123"}}}}}}"#;

        let mut scanner = PostBlockScanner::default();
        assert!(!scanner.found_permalink_target(format!("{open}{route}</script>").as_bytes()));

        let mut scanner = PostBlockScanner::default();
        assert!(scanner.found_permalink_target(
            format!("{open}{route}</script>{open}{target}</script>").as_bytes()
        ));

        // incomplete block must not fire
        let mut scanner = PostBlockScanner::default();
        assert!(!scanner.found_permalink_target(format!("{open}{target}").as_bytes()));
    }

    #[test]
    fn scanner_matches_across_chunk_boundaries() {
        let open = r#"<script type="application/json" data-content-len="42" data-sjs>"#;
        let body = r#"{"i18n_reaction_count":"1K","id":"123"}"#;
        let full = format!("{open}{body}</script>");
        let bytes = full.as_bytes();

        let mut scanner = PostBlockScanner::default();
        let mut fired_at = None;
        for end in 1..=bytes.len() {
            if scanner.found_match(&bytes[..end], "123") {
                fired_at = Some(end);
                break;
            }
        }

        assert_eq!(fired_at, Some(bytes.len()));
    }

    #[test]
    fn comment_parent_needs_exactly_one_story_with_the_posts_id() {
        let parent = |path: &str, html: &str| {
            let page = fixtures::page(html.to_owned(), path).unwrap();
            parse_comment_parent(&fixtures::ctx(), path, &page)
        };
        let html = include_str!("fixtures/page_post.html");
        let path = "tintucvtv24/posts/1430839855918548";

        let (post, lookup_id) = parent(path, html).unwrap();
        assert_eq!(post.author_name, "VTV24");
        assert_eq!(lookup_id, None);
        // Without a handle in the page, the lookup a second read would ask for.
        let no_handle = html.replace(
            r#""url":"https://www.facebook.com/tintucvtv24""#,
            r#""n":0"#,
        );
        let (_, lookup_id) = parent(path, &no_handle).unwrap();
        assert_eq!(lookup_id.as_deref(), Some("100069776410903"));

        assert!(parent(path, &html.repeat(2)).is_none());
        assert!(parent("tintucvtv24/posts/999", html).is_none());
        // Matched by its place on the page only, not by id.
        assert!(parent("tintucvtv24/posts/pfbid0abc", html).is_none());
    }
}
