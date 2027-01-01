//! Lock-free hot configuration reloading powered by [`ArcSwap`] and Unix `SIGHUP`.
//!
//! Instead of protecting the router, balancers, `[pool]` settings, rate limiters, compression
//! policy, and TLS SNI certificates with an `RwLock` (which causes cache-line bouncing across
//! worker cores on every request), runtime state is wrapped in an immutable [`AppState`]
//! snapshot. Readers call `state.load()` without blocking; writers validate the new config and
//! swap the pointer atomically via `state.store(...)`. Dropping the old [`AppState`]
//! automatically stops its background health check and ACME renewal tasks.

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
use crate::config::{CompressionConfig, Config, PoolConfig};
use crate::metrics::{Metrics, UpstreamMetrics};
use crate::proxy::rate_limit::IpRateLimiter;
use crate::router::Router;
use crate::server::acme::{AcmeChallengeStore, load_cached_acme_certs, spawn_acme_manager};
use crate::server::tls::{SniCertResolver, build_tls_acceptor_with_resolver};

pub type SharedState = Arc<ArcSwap<AppState>>;

static NEXT_POOL_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Runtime entry for a named upstream combining its load balancer and sharded Prometheus metrics.
#[derive(Clone)]
pub struct UpstreamEntry {
    pub balancer: Arc<dyn LoadBalancer>,
    pub metrics: Arc<UpstreamMetrics>,
}

/// Immutable runtime snapshot swapped atomically on `SIGHUP` hot reloads.
pub struct AppState {
    pub router: Router,
    pub upstreams: HashMap<String, UpstreamEntry>,
    pub pool: PoolConfig,
    /// Monotonic counter incremented when `[pool]` changes so thread-local clients can rebuild.
    pub pool_generation: u64,
    pub request_timeout: Duration,
    pub add_forwarded_headers: bool,
    pub max_body_size: Option<u64>,
    pub request_id: bool,
    pub access_log: bool,
    pub max_retries: usize,
    pub compression: CompressionConfig,
    pub rate_limiter: Option<Arc<IpRateLimiter>>,
    pub redirect_http_to_https: bool,
    pub https_redirect_port: Option<u16>,
    pub tls_acceptor: Option<TlsAcceptor>,
    pub tls_resolver: Option<Arc<SniCertResolver>>,
    pub acme_challenges: Option<Arc<AcmeChallengeStore>>,
    bg_stop_tx: watch::Sender<bool>,
}

impl AppState {
    pub fn from_config(cfg: &Config) -> Result<Self> {
        Self::from_config_with_prev(cfg, None, None)
    }

    pub fn from_config_with_metrics(cfg: &Config, metrics: Arc<Metrics>) -> Result<Self> {
        Self::from_config_with_prev(cfg, None, Some(metrics))
    }

    pub fn from_config_with_prev(
        cfg: &Config,
        prev: Option<&AppState>,
        metrics: Option<Arc<Metrics>>,
    ) -> Result<Self> {
        let (bg_stop_tx, bg_stop_rx) = watch::channel(false);
        let mut upstreams: HashMap<String, UpstreamEntry> =
            HashMap::with_capacity(cfg.upstreams.len());

        for upstream in &cfg.upstreams {
            let balancer = build_balancer(upstream)
                .with_context(|| format!("failed to build upstream '{}'", upstream.name))?;
            if let Some(hc_cfg) = &upstream.health_check {
                health::spawn_active_health_checker(
                    upstream.name.clone(),
                    Arc::clone(&balancer),
                    hc_cfg.clone(),
                    bg_stop_rx.clone(),
                );
            }
            // Preserve existing sharded counters across SIGHUP reloads so Prometheus counters remain monotonic.
            let up_metrics = prev
                .and_then(|old| old.upstreams.get(&upstream.name))
                .map(|entry| Arc::clone(&entry.metrics))
                .unwrap_or_default();

            upstreams.insert(
                upstream.name.clone(),
                UpstreamEntry {
                    balancer,
                    metrics: up_metrics,
                },
            );
        }

        let router = Router::from_config(&cfg.routes, &upstreams)
            .context("failed to compile routing table")?;

        let (tls_acceptor, tls_resolver, acme_challenges) = match &cfg.tls {
            Some(tls_cfg) => {
                let (acceptor, resolver) = build_tls_acceptor_with_resolver(tls_cfg)?;
                let challenges = if let Some(acme_cfg) = &tls_cfg.acme {
                    load_cached_acme_certs(acme_cfg, &resolver);
                    let store = prev
                        .and_then(|old| old.acme_challenges.clone())
                        .unwrap_or_default();
                    let acme_metrics = metrics.unwrap_or_default();
                    spawn_acme_manager(
                        acme_cfg.clone(),
                        Arc::clone(&resolver),
                        Arc::clone(&store),
                        acme_metrics,
                        bg_stop_rx.clone(),
                    );
                    Some(store)
                } else {
                    None
                };
                (Some(acceptor), Some(resolver), challenges)
            }
            None => (None, None, None),
        };

        let pool_generation = match prev {
            Some(old) if old.pool == cfg.pool => old.pool_generation,
            _ => NEXT_POOL_GENERATION.fetch_add(1, Ordering::Relaxed),
        };

        let rate_limiter = cfg
            .server
            .rate_limit
            .as_ref()
            .map(IpRateLimiter::from_config);

        Ok(Self {
            router,
            upstreams,
            pool: cfg.pool.clone(),
            pool_generation,
            request_timeout: cfg.request_timeout(),
            add_forwarded_headers: cfg.server.add_forwarded_headers,
            max_body_size: cfg.server.max_body_size,
            request_id: cfg.server.request_id,
            access_log: cfg.server.access_log,
            max_retries: cfg.pool.max_retries,
            compression: cfg.compression.clone(),
            rate_limiter,
            redirect_http_to_https: cfg.server.redirect_http_to_https,
            https_redirect_port: cfg.server.https_redirect_port,
            tls_acceptor,
            tls_resolver,
            acme_challenges,
            bg_stop_tx,
        })
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        // Signal background health checkers and ACME tasks attached to the superseded snapshot to exit.
        let _ = self.bg_stop_tx.send(true);
    }
}

pub fn reload_from_file(path: &PathBuf, state: &SharedState, metrics: &Arc<Metrics>) -> Result<()> {
    let new_cfg = Config::from_file(path)
        .with_context(|| format!("failed to read config {}", path.display()))?;
    new_cfg
        .validate()
        .with_context(|| format!("invalid reloaded config {}", path.display()))?;

    let prev = state.load();
    let new_state =
        AppState::from_config_with_prev(&new_cfg, Some(&prev), Some(Arc::clone(metrics)))?;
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
