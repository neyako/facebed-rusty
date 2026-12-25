# Architecture

## Layout

```
Cargo.toml                cargo manifest
src/
  main.rs                 entry, clap args, startup cookie check, SIGHUP reload, axum bootstrap
  config.rs               YAML config schema (host, port, timezone, banned_users, notifier_webhook)
  cookies.rs              CookieJar: accounts from cookies*.json + useragents.json, cooldown,
                          failure counts, per-group/profile affinity
  crawler.rs              UA regex: bots get embeds, humans get 301
  embed.rs                OpenGraph HTML output (full / reel / oversized / error / timeout / redirect)
  embed_cache.rs          90s cache of rendered embeds, Activity posts, resolved share links
                          (15s while a cut-short photo grid still lacks photos), and
                          20s of posts no account could see
  ttl_map.rs              TtlMap: the bounded expiring map behind every cache
  markdown.rs             group-post Markdown tokenizer shared by embed.rs and activity.rs
  activity.rs             Mastodon-style Activity JSON Discord reads for rich embeds
  activity_test.rs        its tests
  error.rs                FacebedError + user-visible codes C / P / U (and T for timeouts)
  fetch.rs                Fetcher: HTTP, login-wall check, share resolution, JSON-blob extraction;
                          fetch_until / fetch_until_with stop a streaming read once the caller has
                          enough; posts also cap it at PARTIAL_STREAM_DEADLINE (4.5s)
                          and flag cut prefixes via FetchedPage::was_cut_by_deadline
  jq.rs                   recursive Value walker (first/all/has/enumerate)
  notifier.rs             Discord webhook on its own client, fire-and-forget tokio::spawn
  routes/
    mod.rs                router, catch-all embed handler, scrape-and-render, error responses
    dispatch.rs           path rewrites + parser choice (`route`), ParserKind, affinity scope key
    activity.rs           Activity endpoints (`/api/v1/statuses/:id`, `/users/:user/statuses/:id`)
    race.rs               account race (`race_identities`), account health
  url_clean.rs            strip mobile tracking params, share_url override
  parsers/
    mod.rs                ParsedPost struct, ParserCtx
    util.rs               Story (recursive attached_story), images_from_post, video_link_in_node,
                          direct_video_link, find_in_object_with_id, JsonBlockScanner
    json_post.rs          default post (groups, /posts, /permalink.php, /story.php)
    single_photo.rs       /photo, /photo.php
    photocom.rs           image-in-comment (?type=3), album-photo fallback
    photo_set.rs          rest of a cut-short photo grid from /media/set/ (early-stop read)
    reels.rs              /reel/<id>
    video_watch.rs        /watch and <page>/videos/<id>
    stories.rs            24-hour stories /stories/<author_id>/<media_id>
    comment.rs            comment permalink (?comment_id=)
    fixtures.rs           parser tests on minimized real pages + the capture tool
    fixtures/             the fixture pages
assets/                   favicon (Minecraft bed), banner, index.html home page, demo-*.webp
                          (README screenshots cropped for the home page), README images.
                          All but the README images are compiled into the binary;
                          `root` fills `{|HOST|}` from the request
Dockerfile                multi-stage musl build → scratch image; jemalloc replaces musl's malloc
                          (main.rs), tuned here to stay inside the 256 MB below
docker-compose.yml        compose example with volume mounts
config.example.yaml       config template
cookies.example.json      cookies template (both single + multi-account shapes)
useragents.example.json   per-account user-agent sidecar template
.github/workflows/
  docker-build.yml        fmt + clippy + test, then multi-arch ghcr.io build (native runners)
```

## Runtime config

YAML file passed via `-c <path>`. Defaults in `Config::default()` (config.rs). Keys:

- `host`, `port`: bind address.
- `timezone`: hours offset from UTC, -12..14, used by embed timestamps.
- `banned_users`: Vec of FB author IDs; matching posts return a canned "Banned" embed.
- `notifier_webhook`: Discord webhook URL for parser bugs and cookie-account alerts.

Validation in `Config::load()`. Missing keys fall through to defaults (serde `default` attr).

CLI flags: `-c/--config`, `--cookies <path>` (default `./cookies.json`),
`--dump <fb path>` + `--dump-dir` (fetch one page with the cookie, write `page.html`
and every JSON block, exit; the input for parser fixtures).

Cookies are optional. `cookies.json` plus every sibling `cookies*.json` is loaded,
each as either:
- a flat Cookie-Editor array: one account, labeled from the file name
  (`cookies-alice.json` → `alice`, `cookies.json` → `default`), also accepted
  wrapped as `{"url": ..., "cookies": [...]}`, or
- `{"accounts": [{"label": ..., "entries": [...]}]}`: several accounts.

`useragents.json` next to them maps labels to a user agent. At startup every account
is checked live against Facebook; bad ones page the webhook, and those Facebook sent to a
login or checkpoint page start in cooldown (a network error does not count). `SIGHUP` reloads config
and cookies (`CookieJar::load_strict`: a malformed file or unreadable directory keeps the running jar;
`inherit_state` keeps affinity, and cooldowns for accounts whose cookie is unchanged).

## Architecture

### Request flow

1. `axum::Router` (`routes/mod.rs::router`) serves `/`, `/favicon.ico`, `/banner.png`,
   `/demo-*.webp`, `/healthz` (counts only), `/oembed.json` (author/provider line Discord reads),
   the Activity routes `/api/v1/statuses/:id` and `/users/:user/statuses/:id`, and
   every other path via `catch_all`.
2. Crawler UA gate (`crawler::is_crawler`): non-crawlers get a 301 + `format_redirect_page`.
3. Share links (`share/...`): resolved via `fetch::resolve_share_link` (cached 90s)
   and re-dispatched through the normal `route` → `process_with_deadline` pipeline so
   share links reuse the canonical embed cache, Activity cache, video size probe, and
   error/timeout handling. The client's redirect policy stops at the hop that leaves
   `/share/` (`leaves_share_link`, except `/share/[rv]/` follows one intermediate
   `/story.php` hop before stopping) and at the hop leaving `/profile.php`
   (`leaves_profile_link`), reading `Location` instead of making Facebook render the
   target page (+90-500ms). Share-body fallback reads only until `</head>`.
   Accounts are asked one at a time in `priority_order`, then guest once if that ends
   within `SHARE_GUEST_DEADLINE` (5s) and no account landed on a group page (a private
   group, which guests cannot see either). A login, checkpoint or recovery address, from the
   redirect or the page's canonical link, is never the target: it penalizes the account
   (`race::resolve_share`, same rules as a scrape) and the next one is asked.
4. `url_clean::clean_path` strips tracking params (`fs`, `mibextid`, `rdid`, `share_url`,
   `fbclid`, `utm_*`, etc). `locale` stays: it changes the page language.
5. Rewrites: `groups/<id>/?multi_permalinks=<post>` → group post,
   `<page>/photos/<slug>/<id>` → `photo.php?fbid=<id>`, `/videos/<id>` → `reel/<id>`,
   `reel/<a>/<b>` → `reel/<b>` (query strings preserved).
6. Dispatch, in order:
   - `type=3` query → `photocom`
   - `comment_id` query → `comment`; if the page lacks the comment `(ccn)`, the
     comment params are stripped and the post is embedded instead: from the page
     already read when it can be (see `comment` below), else by re-dispatching
   - `^/?stories/\d+/[A-Za-z0-9=_-]+` → `stories`
   - `^/?reel/[0-9]+` → `reels`
   - `^/*photo(\.php)*/*$` → `single_photo`
   - `^/*watch` or `<page>/videos/<id>` → `video_watch`
   - `is_facebook_url()` (groups/permalink/story/posts/photo) → `json_post`
   - else → error embed code `C`
7. `process`: rendered embeds are cached 90s and concurrent requests for the same
   cache key coalesce via `pending_embeds` (the key ignores a trailing slash, the
   fetched URL keeps it); at most `MAX_INFLIGHT_FETCHES` (16)
   scrapes run at once, the rest get a fast 503. The scrape races accounts
   (see Multi-cookie below) under an 8.5s budget (`DISCORD_RESPONSE_BUDGET`, Discord
   gives up at ~10s); past it the timeout embed `[T]` is returned.
8. `routes::render` picks `format_full_post_embed` (image card) or
   `format_reel_post_embed` (video card). Reels/Watch and video-only posts use the
   video card; mixed posts use the image grid. The Activity JSON gallery carries up to
   10 images (`activity::MAX_GALLERY_MEDIA`, Discord's gallery limit; past five needs
   `photo_set`, see Parsers); plain OG embeds carry 4 (`embed::MAX_OG_IMAGES`). Past the
   limit the footer says `contains N+ media`, counting a cut-short grid in full
   (`ParsedPost::media_count`).

### Memory

These keep `MAX_INFLIGHT_FETCHES` (16) scrapes of large pages inside a 256 MB process:

- `fetch::MAX_PAGE_BYTES` (8 MB; the largest real page seen is 7.9 MB): a longer page is cut there
  and the prefix parsed. A `Parse` error on a cut page says so and carries no HTML.
- `main::MAX_PARSER_THREADS` (2): concurrent parses. Works because parsing is synchronous on the
  Tokio workers: don't move it to `spawn_blocking` or hold a `FetchedPage` across an `.await`.
  Fixed on purpose: 16 scrapes of ~1.4s with ~13ms of CPU each need about 0.15 of a core.
- `fetch::HEDGE_PAGE_BUDGET` (96 MB): hedged reads are dropped while page bodies hold more. First
  attempts and failovers never are.

### Parsers

Each parser module exposes an async `process(ctx, post_path) -> FacebedResult<ParsedPost>`
(or `json_post::process_draft`, `comment::CommentRead`) called from `routes::run_parser`. It fetches with
`ctx.fetcher.fetch(post_path)` (or streaming early-stop for posts and reels, and guest reads of comments and watch pages) and hands
the `FetchedPage` to a sync parse function (`parse_page`, `parse_reel`, `parse_fetched_post`)
that tests call directly. Parsing uses `FetchedPage::json_block_texts` +
`jq::first/all/has` to drill into FB's JSON blobs.

- **`json_post`** (`parsers/json_post.rs`) — default post. Tries `data.comet_ufi_summary_and_actions_renderer`, then `node_v2.comet_sections`, then `node.comet_sections`, then group hoisted feed. Builds a `Story` (`util::Story::from_json`) which recursively handles `attached_story` for shared posts. Streams via `fetch_until` with `PARTIAL_STREAM_DEADLINE` (4.5s) to cut throttled gated-group shells early.
  Guests at random get an empty shell of a public page post: status 200, ~360 KB, the
  post's `og:` tags in the head but no post data, only the login preloader (so it
  counts as a login wall). The same URL usually works a moment later, so
  `read_past_shell` reads it once more as the same identity, capped at 3s and only with
  4s of budget left. A second shell, or a second read that fails, gives the first
  error. Pages without those tags, group posts and reads with a cookie (where the shell
  probably means the cookie is dead) are read once.
  A post page renders at most five photos of a grid (`all_subattachments.count` > nodes);
  `Story` keeps its `mediaset_token` and `count` as `ParsedPost::photo_set`, and after
  the race `photo_set::fetch_photos` reads `/media/set/?set=<token>&type=3` until the
  `album.media.edges` block (~30% of a ~3 MB page, ~0.45s). `add_photos` appends only
  photos the post lacks: the post page's renditions are larger (2048 vs 960 px).
  `missing_photo_set` skips grids the page showed only videos of, so a video card
  never turns into a photo gallery.
- **`single_photo`** (`single_photo.rs`) — `/photo` URLs. Reads the target-bound `currMedia.image.uri` first, then falls back to the target `currMedia` block's `prefetch_uris_v2` (preserving `-1` profile photos), untargeted `currMedia`, and filtered `prefetch_uris_v2` (skipping static `rsrc.php` icons, avatars, and comment stickers).
- **`photocom`** (`photocom.rs`) — `?type=3` image-in-comment. Adds `(💬)` suffix to author; plain album photos (`set=a.<album>`) carry no `attached_comment` and fall back to `single_photo::parse_page`.
- **`reels`** (`reels.rs`) — short-form video. `select_content_node` matches `creation_story` with `short_form_video_context` OR `videoDeliveryResponseFragment` (modern field) OR `videoDeliveryLegacyFields` OR `playable_url`. On a page read without cookies the story's `id` is base64, so for guests only `select_guest_story` then matches `creation_story.short_form_video_context.playback_video.id` against the requested reel. Owner-with-name found by scanning every block (the rich owner lives in a different block from `creation_story`). Stops reading early (`EarlyReel` via `fetch_until_with`): FB generates the ~3.2 MB page while streaming it, and everything the embed reads lands in the first ~40% (~1.3s) of a ~1.8s read. Once the target's reaction block has streamed, each further block about the reel re-parses the prefix, and the read stops only when `parse_reel` succeeds with reactions, date, thumbnail and avatar all filled; otherwise it reads to the end. Matched the full-page result on 18/18 prod reels (2026-12-03). The earlier byte-marker scanner (removed 2026-08-29) stopped on markers alone and a failed parse cost a second full fetch; this one never refetches.
- **`video_watch`** (`video_watch.rs`) — `/watch` and `<page>/videos/<id>` URLs. Target-bound video, owner, thumbnail, and timestamp extraction; the author handle comes from a node with the owner's id that links to the profile (the story's actor), so `profile.php` is asked only when the page has none; generic-watch-feed canonical link → `NoData`. Guest reads stop early (`EarlyWatch` via `fetch_until_with`); reads with a cookie go to the end, because the logged-in layout has not been measured. The target is split over three blocks (delivery, date, owner + feedback) in an order that changes between reads, all within the first 57-72% of a ~1 MB page. Once all three have streamed the prefix is parsed, and the read stops only when video, owner, date and thumbnail are all bound to the target id (`target_bound`), never through a page-wide fallback; otherwise it reads to the end, without a refetch. Nine guest reads of four public videos (2026-12-25) stopped 112-2638 ms before the end of the body with every field equal to the full page: the target's blocks are parts of one Relay response, each sent once, and the only one after the stop (comments) supplies no field the parser takes from it.
- **`stories`** (`stories.rs`) — Searches blocks for `unified_stories_with_notes.edges[].node`, preferring the bucket matching the URL's `<author_id>/<media_id>`, and pulls `playable_url` (video) or `image.uri` (photo) from `attachments[0].media`. Owner from `bucket.owner.name`. Expired or login-walled story → `NoData` (24h auto-expiry).
- **`comment`** (`comment.rs`) — `?comment_id=` permalinks. Finds the comment node by `legacy_fbid`, `comment_id=` inside url fields, or base64-decoding node `id` (`comment:<post>_<id>`). Author rendered as `Name (💬)`; media via the shared `images_from_post`/`video_link_in_node` probes. Guest reads stop early (`EarlyComment` via `fetch_until_with`): a busy post's page is ~7.9 MB, but the comment and its post share one block at ~0.75 MB, and the rest is the author's other posts. Once a block with the comment has streamed, the prefix is parsed (at most 3 times), and the read stops only when it yields that exact comment and exactly one story with the post's id; otherwise it reads to the end, and it never refetches. Every stop matched the full-page result: 554 comment and page pairs from 8 saved guest pages of three posts (2026-12-25). Cookie reads take the whole page, since no logged-in page has been measured. Comment not server-rendered (deep reply, stale id) → for a post, `json_post::parse_comment_parent` embeds it from the same page, for any identity; reels, videos and photos, and pages where the post's id matches no story or several, are read again through the stripped path.

### Video URL extraction (parsers/util.rs::video_link_in_node)

Multi-strategy probe, in order:
1. **Modern:** `videoDeliveryResponseFragment.videoDeliveryResponseResult.progressive_urls[].progressive_url`
2. **Legacy:** `videoDeliveryLegacyFields.browser_native_hd_url` / `browser_native_sd_url` (now usually `null` — fallback only)
3. **Direct:** `playable_url_quality_hd` then `playable_url` (used by Stories, sometimes Reels)

Adding a new FB schema variant? Add a probe to this function — every parser uses it.

### Video size probe, author-handle lookup and photo set (routes/mod.rs::resolve_and_render)

`Fetcher::video_exceeds` HEADs the video URL (~0.6s, capped at 750ms) to catch >25 MB
files Discord's media proxy refuses to inline. fbcdn URLs also carry `bitrate` and (in
base64 `efg`) `duration_s`: when those put the video under half the limit, the embed does
not wait for the HEAD, which checks the estimate in the background. One estimate off by
more than 2x turns the shortcut off until a restart, and only a HEAD can call a video
oversized. The HEAD runs concurrently with the optional `profile.php`
author-handle lookup and the cut-short photo-grid fetch after the account race wins.
The video probe is skipped once the request is older than `VIDEO_PROBE_SKIP_AFTER`
(6s) — past that the crawler budget matters more than the oversize fallback; skipping
behaves like a missing Content-Length header (render inline, let Discord try).

`race::missing_photos` runs only for Activity embeds, capped at 2s and the response
deadline, and skipped with under 1s left. A rate limit or checkpoint on the set page
cools the winning account down; any failure keeps the post page's photos, cached for
15s (`PARTIAL_GALLERY_TTL`) so the next request retries. Activity posts are cached
only from requests that carry an origin, since only those fetch the set. The Activity cold-cache scrape
(`race::scrape_with_accounts`) runs the handle lookup and photo fetch the same way.

### Jq helpers (`jq.rs`)

Recursive walker over `serde_json::Value`. `jq::first(root, "key")` finds first occurrence
anywhere in the tree. `jq::all` collects all. `jq::has(root, &["k1", "k2"])` AND-existence.
This is how the code stays robust against FB shuffling their JSON shape — never hardcode a path,
search by key.

They take any `jq::Tree`: a decoded `Value`, or a page's `JsonBlockText`. Decoding every block
of a page was most of its CPU time, so a search in a block first checks the block's text for
the key or id being searched, and decodes it only on a hit (or when a JSON escape could hide
one). Reading a block any other way (`value()`) decodes it, so nothing has to be declared up
front. Test builds decode every skipped block anyway and panic if it held the word.

### Error codes (error.rs)

- `NoData` → code **C** — restricted content / private group / expired story. No webhook alert.
- `LoginWall` → code **C** — FB ignored the cookie. Counts against the account (see below).
- `RateLimited`, `Checkpointed` → code **C**, and cool the account down.
- `Parse { html, url }` → code **P** — parser bug. Build it with `parse_with` so the page
  HTML rides along; `routes::error_embed_body` posts it to the webhook for offline triage.
- `Http` → code **U**.
- The timeout embed (`format_timeout_embed`) shows **T**; it is not a `FacebedError`.

Codes appear as `[X]` suffix in the error embed title. User-visible. Don't rename.

### Login-wall detection (fetch.rs::is_login_wall)

Checked in `FetchedPage::from_html` before a parser sees the page. A login wall is:
1. `<link rel=canonical>` href matching `/login\b`, or
2. `<meta http-equiv=refresh>` content with `URL=/login`, or
3. `login_data` / `useCometLogInFormQuery` in the body **and** no `i18n_reaction_count`
   (post data wins over a stray login preloader).

Exception (`is_guest_reel`): Facebook sends guests a reel page that has the login
preloader and no `i18n_reaction_count`, but the whole reel. A guest attempt accepts it
when it holds the requested reel. A cookie account never does: a dead cookie can get
that same guest page and must still be penalized. Comment links on a reel pass the same
check and fall back to the reel embed.

`fetch_until` returns the page unchecked, because an empty shell of a public post matches
rule 3 too; `json_post::read_past_shell` runs the check after its second read.

### Multi-cookie / multi-account (cookies.rs, routes/race.rs)

`CookieJar` holds a `Vec<CookieAccount>`, each with a label + entries. Header-based
attachment (no reqwest cookie store).

`scrape_with_accounts` → `race_identities` races identities from `account_order`
(healthy in configured priority, the last winner for this group/profile hoisted first,
cooled-down last). The next identity starts on failure **or** after `ACCOUNT_HEDGE_AFTER`
(3s) with no result; first success wins and the rest are aborted. FB randomly
slow-drips page bodies (~0.3 MB/s vs ~2 MB/s), so the hedge matters even with one
account: then it re-runs the same account, and drops that re-read if it isn't done
within 3s (a slow re-read can never overtake the original on the same page; waiting
for it only delayed private-group errors to ~7.7s). Only healthy accounts hedge;
nothing starts with less than `ATTEMPT_MIN_REMAINING` (3s) of budget left. `fetch::ACCOUNT_OVERRIDE`
carries the attempt's identity (`Some(index)` or `None` = guest).

A connection that dies before or during the response (`is_dropped_connection`) says
nothing about the post or the account, so the same identity is sent once more on a new
connection, at most once per post and only with `ATTEMPT_MIN_REMAINING` left. HTTP
statuses, refused connections and connect timeouts are not resent.

A pooled connection can also die silently. One idle for 3s or more (`PING_AFTER_SILENCE`)
is pinged together with the next request and closed when no pong arrives within 2.5s
(`PING_TIMEOUT`), which leaves time to resend. Facebook answered pings within 0.4s even
while a page paused, and healthy pages pause for up to 2.5s, so a page being read is
normally never pinged: with 1s, the pings delayed hyper's adaptive window (they share a
slot) and could close a slow but live connection too late to resend. A connection that
goes silent mid-page is therefore not rescued. Idle connections are not pinged; Facebook
closes them cleanly after about a minute. The webhook client in `notifier.rs` is separate
and does not ping: a page upload fills a slow uplink, and the ping behind it would time out.

Guest (no cookies) is the last resort, started only after a failure, never as the
slow-read hedge. From the US VPS (tested 2026-09-29) guests load public page/profile
posts and `share/p`/`share/v` targets, but got the login-wall error on reels,
`photo.php` and group posts. For reels the cause may have been our own check: read from
Asia (2026-12-25), the page behind that error held the whole reel, and public Page reels
now load for guests there (see Login-wall detection). Not re-tested from the US. Guest
rescues posts whose author blocked our account or a dead cookie. When
everything fails, `error_to_report` reports a cookie account's `Parse` error first so
parser bugs still reach the webhook.

A post every identity answered for and none could see (`NoData` from accounts, `NoData`
or a login wall from guest) is remembered for 20s (`FAILURE_TTL`) in `race_identities`,
so the embed and Activity routes both skip a repeat race. Not remembered, because a
retry could succeed: blocked accounts, `Http` and `Parse` errors (so repeated parser
bugs still page the webhook), attempts of 4.5s or more (likely cut reads), a race that
ran out of time before trying every identity, and a guest-only login wall. Two limits:
a Facebook 5xx page with no post in it parses as `NoData`, so it is remembered too, and
a `SIGHUP` cookie reload does not clear the entry.

Accounts are penalized (cooldown + failure count toward the @everyone alert) only on
account-level errors: `Checkpointed`, `RateLimited`, `LoginWall`. An account the share
lookup already penalized is not counted again by the scrape of the same request
(`fetch::PENALIZED_ACCOUNTS`). Losing a race is not
evidence: private groups fail everywhere, slow-drips are transient, and "not a member
of this group" is per-scope, which affinity already handles. Affinity keys are
`groups/<id>` / `user/<name>` only; reels/watch/photo.php use priority order.
