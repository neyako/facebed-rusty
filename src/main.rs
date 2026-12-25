use arc_swap::ArcSwap;
use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

mod activity;
mod config;
mod cookies;
mod crawler;
mod embed;
mod embed_cache;
mod error;
mod fetch;
mod jq;
mod markdown;
mod notifier;
mod parsers;
mod routes;
mod ttl_map;
mod url_clean;

use crate::config::Config;
use crate::cookies::CookieJar;
use crate::fetch::Fetcher;
use crate::notifier::Notifier;
use crate::parsers::ParserCtx;
use crate::routes::{router, AppState};

// musl's own malloc takes one global lock, which stalls parallel page parses.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Max Facebook post-renders in flight at once. Excess requests get a fast 503
/// instead of piling concurrent load onto the cookie pool. Tune for your host.
const MAX_INFLIGHT_FETCHES: usize = 16;

/// Pages are parsed synchronously on the runtime's workers, so this also caps
/// concurrent parses. Each large one takes tens of MB, whatever the core count.
const MAX_PARSER_THREADS: usize = 2;

#[derive(Parser, Debug)]
#[command(name = "facebed", about = "Facebook embed proxy server")]
struct Args {
    /// Path to config YAML file (optional — defaults are used if omitted).
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Path to cookies.json (default: ./cookies.json).
    #[arg(long, default_value = "cookies.json")]
    cookies: PathBuf,

    /// Recon: fetch one Facebook path, dump raw HTML + JSON blocks, exit.
    #[arg(long, value_name = "FB_PATH")]
    dump: Option<String>,

    /// Output directory for --dump.
    #[arg(long, default_value = "/tmp/recon_out")]
    dump_dir: PathBuf,
}

fn main() -> anyhow::Result<()> {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cpus.min(MAX_PARSER_THREADS))
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args = Args::parse();

    let config = match &args.config {
        Some(p) => Config::load(p)?,
        None => {
            warn!("no config provided; using defaults");
            Config::default()
        }
    };

    let cookies = Arc::new(ArcSwap::from_pointee(CookieJar::load(&args.cookies)?));
    let fetcher = Arc::new(Fetcher::new(cookies.clone())?);

    if let Some(fb_path) = args.dump.as_deref() {
        let page = fetcher
            .fetch(fb_path)
            .await
            .map_err(|e| anyhow::anyhow!("dump fetch failed: {e}"))?;
        std::fs::create_dir_all(&args.dump_dir)?;
        std::fs::write(args.dump_dir.join("page.html"), &page.html)?;
        let blocks = crate::fetch::get_json_blocks(page.document(), true);
        for (i, block) in blocks.iter().enumerate() {
            std::fs::write(
                args.dump_dir.join(format!("block_{i:03}.json")),
                serde_json::to_string_pretty(block)?,
            )?;
        }
        println!(
            "dumped {} json blocks from {} into {}",
            blocks.len(),
            page.url,
            args.dump_dir.display()
        );
        return Ok(());
    }

    let notifier = Notifier::new(config.notifier_webhook.clone())?;
    let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;
    let config = Arc::new(ArcSwap::from_pointee(config));

    if !cookies.load().is_empty() {
        let check_fetcher = fetcher.clone();
        let check_notifier = notifier.clone();
        tokio::spawn(async move {
            let checks = check_fetcher.check_cookie_accounts().await;
            let mut bad = Vec::new();
            for check in &checks {
                if check.ok {
                    info!(
                        account_index = check.index,
                        account = %check.label,
                        name = %check.account_name.as_deref().unwrap_or("?"),
                        status = ?check.status,
                        "cookie account alive"
                    );
                } else {
                    let reason = check.reason.as_deref().unwrap_or("unknown");
                    warn!(
                        account_index = check.index,
                        account = %check.label,
                        status = ?check.status,
                        reason = %reason,
                        "cookie account bad"
                    );
                    bad.push(format!("{} ({reason})", check.label));
                }
            }
            if !bad.is_empty() {
                check_notifier.warn(
                    format!("@everyone cookie account check failed: {}", bad.join(", ")),
                    None,
                );
            }
        });
    }

    #[cfg(unix)]
    {
        let jar = cookies.clone();
        let cookies_path = args.cookies.clone();
        let cfg_swap = config.clone();
        let cfg_path = args.config.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{signal, SignalKind};
            let mut hup = match signal(SignalKind::hangup()) {
                Ok(s) => s,
                Err(e) => {
                    warn!("cannot install SIGHUP handler: {e}");
                    return;
                }
            };
            while hup.recv().await.is_some() {
                match CookieJar::load_strict(&cookies_path) {
                    Ok(new_jar) => {
                        new_jar.inherit_state(&jar.load());
                        let n = new_jar.len();
                        jar.store(Arc::new(new_jar));
                        info!("reloaded {n} cookie account(s) on SIGHUP");
                    }
                    Err(e) => warn!("cookie reload failed: {e}"),
                }
                if let Some(p) = &cfg_path {
                    match Config::load(p) {
                        Ok(new_cfg) => {
                            cfg_swap.store(Arc::new(new_cfg));
                            info!(
                                "reloaded config on SIGHUP (timezone + banned_users live; host/port/webhook need restart)"
                            );
                        }
                        Err(e) => warn!("config reload failed: {e}"),
                    }
                }
            }
        });
    }

    let ctx = Arc::new(ParserCtx { fetcher, config });

    let state = AppState {
        ctx,
        notifier,
        embed_cache: Arc::new(std::sync::Mutex::new(
            crate::embed_cache::EmbedCache::default(),
        )),
        fetch_limit: Arc::new(tokio::sync::Semaphore::new(MAX_INFLIGHT_FETCHES)),
        pending_activity: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        pending_embeds: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        pending_shares: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        metrics: Arc::new(crate::routes::Metrics::default()),
        started_at: std::time::Instant::now(),
    };
    let app = router(state).layer(
        tower_http::trace::TraceLayer::new_for_http()
            .make_span_with(tower_http::trace::DefaultMakeSpan::new().level(tracing::Level::DEBUG))
            .on_response(tower_http::trace::DefaultOnResponse::new().level(tracing::Level::DEBUG)),
    );

    info!("listening on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
