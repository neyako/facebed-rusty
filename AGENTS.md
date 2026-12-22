# AGENTS.md

## What this is

`facebed` — Facebook URL → OpenGraph embed proxy for Discord/messaging apps. User replaces
`facebook.com` with `facebed.com`; server scrapes the post and returns minimal HTML with OG
meta tags. Crawlers (Discord, Slack, etc.) see the embed; humans get a 301 to Facebook.

Not affiliated with Meta. Single-maintainer project.

The codebase was ported from Python (Bottle) to **Rust** (axum + reqwest + scraper) in May 2026
for memory safety and a smaller deploy artifact. The original Python implementation has been
deleted — `git log` is the only place left to read it.

## Checks

Formatting: `cargo fmt` (rustfmt, 2021 edition). CI enforces `cargo fmt --check`,
`cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked`
(`.github/workflows/docker-build.yml`), so run all three before pushing.
Rust 1.86+ required (rust-version in Cargo.toml).

## Architecture

Read [docs/architecture.md](docs/architecture.md) before changing request flow, a parser, the
account race, caching, cookies or config, and update it in the same change. It holds the file
map, the dispatch order, what each parser looks for, and the measurements behind the timeouts.

## Patterns to follow

- **New URL scheme**: add parser file under `src/parsers/`, declare in `parsers/mod.rs`,
  add `ParserKind` variant + regex in `routes/dispatch.rs`, wire it into `select_kind` BEFORE the `is_facebook_url`
  fallback. Keep fetch and parse separate so a fixture test can cover it.
- **Robust JSON extraction**: never index FB JSON by hardcoded path. Use `jq::first/all/has` to
  search by key. If you must hardcode a path because key names collide, add a TODO + recon notes.
- **HTML output**: `format!` with raw strings `r##"..."##` (need double-pound when content has
  `"#` like CSS color codes). Always `html_escape::encode_quoted_attribute` (via `escape_attr` in
  embed.rs) for user-derived text and `quote()` for URLs.
- **Errors**: build via `FacebedError::parse_with(msg, html, url)` so the html gets attached to
  Discord. Use short tags like `(cn)`/`(vn)`/`(own)` matching where it failed — useful when
  grepping logs.
- **Warnings to maintainer**: `notifier.warn(msg, Some((filename, bytes)))` — non-blocking,
  spawned. No-ops without webhook configured.

## What NOT to do

- Don't add a heavy web framework (rocket, actix). Stick with axum.
- Don't refactor parsers into a single base struct — each FB URL type has a genuinely different
  JSON shape, the per-file duplication is intentional.
- Don't change error code letters `C/P/U/T` — user-visible in embed titles, used to triage from
  screenshots.
- Don't drop the crawler-UA check — humans must get redirected, not the embed.

## Running

Local: `cargo run -- -c config.yaml` (or no `-c` for built-in defaults).
Docker: `docker compose up -d --build`. Assets are compiled in; the image is just the binary.

To verify changes: hit `localhost:9812/<facebook-path>` with `curl -A 'Discordbot/2.0'` and
inspect the returned HTML's OG tags.

`RUST_LOG=debug` for verbose tracing.

## Tests

`cargo test --locked`: focused unit tests next to the code, including the
account race on a paused clock (`routes/race.rs`) and parser fixtures (`parsers/fixtures.rs`).

Parser fixtures are real pages minimized to the JSON the output depends on. When
Facebook changes a shape, capture the page with `--dump`, run the ignored
`capture_fixture` tool (usage in `parsers/fixtures.rs`), and assert the fields that
matter. The repo is public: only use public Page content, and read the fixture before
committing it (the tool strips tokens and redacts the account, but check).

## Commit style

Look at `git log --oneline` — short imperative subjects, no Conventional Commits prefix,
body only when "why" isn't obvious. Match that.
