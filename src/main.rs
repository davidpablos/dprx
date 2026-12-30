#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::info;
use tracing_subscriber::EnvFilter;

use dprx::config::{Config, RuntimeMode};
use dprx::server::runtime;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug, Parser)]
#[command(
    name = "dprx",
    version,
    about = "High-performance HTTP/1.1 & HTTP/2 TLS reverse proxy in Rust (Tokio + Hyper 1.x + rustls)"
)]
struct Cli {
    /// Path to TOML configuration file.
    #[arg(short, long, default_value = "dprx.toml")]
    config: PathBuf,

    /// Parse and validate configuration, print summary, and exit.
    #[arg(long)]
    validate: bool,

    /// Override worker count defined in configuration.
    #[arg(long)]
    workers: Option<usize>,

    /// Override runtime execution model (multi-thread or thread-per-core).
    #[arg(long, value_enum)]
    runtime: Option<RuntimeMode>,
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

fn main() -> Result<()> {
    init_tracing();

    let cli = Cli::parse();
    let mut cfg = Config::from_file(&cli.config)
        .with_context(|| format!("failed to load configuration from {}", cli.config.display()))?;

    if let Some(workers) = cli.workers {
        if workers == 0 {
            anyhow::bail!("--workers must be greater than 0");
        }
        cfg.server.workers = Some(workers);
    }

    if let Some(mode) = cli.runtime {
        cfg.server.runtime = mode;
    }

    cfg.validate()
        .with_context(|| format!("invalid configuration in {}", cli.config.display()))?;

    if cli.validate {
        let tls_listeners = cfg.tls.as_ref().map_or(0, |t| t.listen.len());
        println!(
            "Configuration OK: {} HTTP listener(s), {} HTTPS listener(s), {} upstream(s), {} route(s), runtime={:?}, workers={}",
            cfg.server.listen.len(),
            tls_listeners,
            cfg.upstreams.len(),
            cfg.routes.len(),
            cfg.server.runtime,
            cfg.effective_workers(),
        );
        return Ok(());
    }

    info!(
        config = %cli.config.display(),
        runtime = ?cfg.server.runtime,
        workers = cfg.effective_workers(),
        http_listeners = ?cfg.server.listen,
        https_listeners = ?cfg.tls.as_ref().map(|t| &t.listen),
        "starting dprx"
    );

    runtime::run(cfg, cli.config)
}
