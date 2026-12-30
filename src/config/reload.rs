//! Lock-free hot configuration reloading powered by [`ArcSwap`] and Unix `SIGHUP`.
//!
//! Instead of protecting the router, balancers, `[pool]` settings, and TLS certificates
//! with an `RwLock` (which causes cache-line bouncing across worker cores on every request),
//! runtime state is wrapped in an immutable [`AppState`] snapshot. Readers call
//! `state.load()` without blocking; writers validate the new config and swap the pointer
//! atomically via `state.store(...)`. Dropping the old [`AppState`] automatically stops
//! its background health check tasks.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tracing::{error, info};

use crate::balancer::{LoadBalancer, build_balancer, health};
use crate::config::{Config, PoolConfig};
use crate::metrics::Metrics;
use crate::router::Router;
use crate::server::tls::build_tls_acceptor;

pub type SharedState = Arc<ArcSwap<AppState>>;

static NEXT_POOL_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Immutable runtime snapshot swapped atomically on `SIGHUP` hot reloads.
pub struct AppState {
    pub router: Router,
    pub pool: PoolConfig,
    /// Monotonic counter incremented when `[pool]` changes so thread-local clients can rebuild.
    pub pool_generation: u64,
    pub request_timeout: Duration,
    pub add_forwarded_headers: bool,
    pub max_body_size: Option<u64>,
    pub request_id: bool,
    pub max_retries: usize,
    pub tls_acceptor: Option<TlsAcceptor>,
    health_stop_tx: watch::Sender<bool>,
}

impl AppState {
    pub fn from_config(cfg: &Config) -> Result<Self> {
        Self::from_config_with_prev(cfg, None)
    }

    pub fn from_config_with_prev(cfg: &Config, prev: Option<&AppState>) -> Result<Self> {
        let (health_stop_tx, health_stop_rx) = watch::channel(false);
        let mut balancers: HashMap<String, Arc<dyn LoadBalancer>> =
            HashMap::with_capacity(cfg.upstreams.len());

        for upstream in &cfg.upstreams {
            let balancer = build_balancer(upstream)
                .with_context(|| format!("failed to build upstream '{}'", upstream.name))?;
            if let Some(hc_cfg) = &upstream.health_check {
                health::spawn_active_health_checker(
                    upstream.name.clone(),
                    Arc::clone(&balancer),
                    hc_cfg.clone(),
                    health_stop_rx.clone(),
                );
            }
            balancers.insert(upstream.name.clone(), balancer);
        }

        let router = Router::from_config(&cfg.routes, &balancers)
            .context("failed to compile routing table")?;

        let tls_acceptor = match &cfg.tls {
            Some(tls_cfg) => Some(build_tls_acceptor(tls_cfg)?),
            None => None,
        };

        let pool_generation = match prev {
            Some(old) if old.pool == cfg.pool => old.pool_generation,
            _ => NEXT_POOL_GENERATION.fetch_add(1, Ordering::Relaxed),
        };

        Ok(Self {
            router,
            pool: cfg.pool.clone(),
            pool_generation,
            request_timeout: cfg.request_timeout(),
            add_forwarded_headers: cfg.server.add_forwarded_headers,
            max_body_size: cfg.server.max_body_size,
            request_id: cfg.server.request_id,
            max_retries: cfg.pool.max_retries,
            tls_acceptor,
            health_stop_tx,
        })
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        // Signal background health checkers attached to the superseded snapshot to exit.
        let _ = self.health_stop_tx.send(true);
    }
}

pub fn reload_from_file(path: &PathBuf, state: &SharedState, metrics: &Metrics) -> Result<()> {
    let new_cfg = Config::from_file(path)
        .with_context(|| format!("failed to read config {}", path.display()))?;
    new_cfg
        .validate()
        .with_context(|| format!("invalid reloaded config {}", path.display()))?;

    let prev = state.load();
    let new_state = AppState::from_config_with_prev(&new_cfg, Some(&prev))?;
    state.store(Arc::new(new_state));
    metrics.inc_config_reloads();
    Ok(())
}

#[cfg(unix)]
pub fn spawn_sighup_reloader(
    config_path: PathBuf,
    state: SharedState,
    metrics: Arc<Metrics>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut sighup = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        {
            Ok(s) => s,
            Err(e) => {
                error!(error = %e, "failed to register SIGHUP handler; hot reload disabled");
                return;
            }
        };

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                sig = sighup.recv() => {
                    if sig.is_none() {
                        break;
                    }
                    info!(path = %config_path.display(), "received SIGHUP, reloading configuration");
                    match reload_from_file(&config_path, &state, &metrics) {
                        Ok(()) => info!("configuration reloaded successfully"),
                        Err(e) => error!(error = %e, "hot reload rejected; keeping previous configuration"),
                    }
                }
            }
        }
    })
}

#[cfg(not(unix))]
pub fn spawn_sighup_reloader(
    _config_path: PathBuf,
    _state: SharedState,
    _metrics: Arc<Metrics>,
    _shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async {})
}
