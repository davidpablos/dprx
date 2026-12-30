//! Lock-free, cache-line-sharded Prometheus metrics and `/metrics` HTTP server.
//!
//! # Why sharding?
//!
//! On multi-core machines handling 200k+ req/s, incrementing a single shared `AtomicU64`
//! from every worker thread forces the CPU cache line to bounce constantly between L1
//! caches (MESI invalidation traffic). By assigning each thread its own 64-byte-aligned
//! `MetricsShard`, hot-path increments stay local to the core's L1 cache. Scraping
//! `/metrics` is rare (cold path), so summing across all shards has negligible cost.

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};

use bytes::Bytes;
use http::{Response, StatusCode, header};
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{error, info};

/// Number of cache-line-aligned metric shards (power of two for cheap indexing).
const NUM_SHARDS: usize = 16;

static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Each OS worker thread gets a fixed shard index on first access.
    static THREAD_SHARD: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) % NUM_SHARDS;
}

/// Aligns the wrapped value to a 64-byte cache line to prevent false sharing.
#[repr(align(64))]
#[derive(Default)]
struct CachePadded<T>(T);

/// Per-shard request and error counters isolated on their own 64-byte cache line.
#[repr(align(64))]
#[derive(Default)]
struct MetricsShard {
    requests_total: AtomicU64,
    requests_2xx: AtomicU64,
    requests_4xx: AtomicU64,
    requests_5xx: AtomicU64,
    upstream_errors_total: AtomicU64,
    upstream_timeouts_total: AtomicU64,
    upgrades_total: AtomicU64,
}

/// Global proxy metrics container shared across all worker threads via `Arc`.
pub struct Metrics {
    shards: [MetricsShard; NUM_SHARDS],
    active_connections: CachePadded<AtomicI64>,
    config_reloads_total: CachePadded<AtomicU64>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| MetricsShard::default()),
            active_connections: CachePadded(AtomicI64::new(0)),
            config_reloads_total: CachePadded(AtomicU64::new(0)),
        }
    }
}

/// RAII guard that increments `active_connections` on creation and decrements on `Drop`.
///
/// Guarantees accurate connection accounting even when a connection task terminates
/// early due to client disconnect or graceful shutdown timeout.
pub struct ActiveConnectionGuard {
    metrics: Arc<Metrics>,
}

impl ActiveConnectionGuard {
    pub fn new(metrics: Arc<Metrics>) -> Self {
        metrics.active_connections.0.fetch_add(1, Ordering::Relaxed);
        Self { metrics }
    }
}

impl Drop for ActiveConnectionGuard {
    fn drop(&mut self) {
        self.metrics
            .active_connections
            .0
            .fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct AggregatedMetrics {
    requests_total: u64,
    requests_2xx: u64,
    requests_4xx: u64,
    requests_5xx: u64,
    upstream_errors_total: u64,
    upstream_timeouts_total: u64,
    upgrades_total: u64,
}

impl Metrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    #[inline]
    fn current_shard(&self) -> &MetricsShard {
        let idx = THREAD_SHARD.with(|&i| i);
        &self.shards[idx]
    }

    #[inline]
    pub fn inc_requests(&self) {
        self.current_shard()
            .requests_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_status(&self, status: StatusCode) {
        let shard = self.current_shard();
        let code = status.as_u16();
        if (200..300).contains(&code) {
            shard.requests_2xx.fetch_add(1, Ordering::Relaxed);
        } else if (400..500).contains(&code) {
            shard.requests_4xx.fetch_add(1, Ordering::Relaxed);
        } else if code >= 500 {
            shard.requests_5xx.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn inc_upstream_errors(&self) {
        self.current_shard()
            .upstream_errors_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_upstream_timeouts(&self) {
        self.current_shard()
            .upstream_timeouts_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_upgrades(&self) {
        self.current_shard()
            .upgrades_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_config_reloads(&self) {
        self.config_reloads_total.0.fetch_add(1, Ordering::Relaxed);
    }

    fn aggregate(&self) -> AggregatedMetrics {
        let mut total = AggregatedMetrics::default();
        for shard in &self.shards {
            total.requests_total += shard.requests_total.load(Ordering::Relaxed);
            total.requests_2xx += shard.requests_2xx.load(Ordering::Relaxed);
            total.requests_4xx += shard.requests_4xx.load(Ordering::Relaxed);
            total.requests_5xx += shard.requests_5xx.load(Ordering::Relaxed);
            total.upstream_errors_total += shard.upstream_errors_total.load(Ordering::Relaxed);
            total.upstream_timeouts_total += shard.upstream_timeouts_total.load(Ordering::Relaxed);
            total.upgrades_total += shard.upgrades_total.load(Ordering::Relaxed);
        }
        total
    }

    pub fn requests_total(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.requests_total.load(Ordering::Relaxed))
            .sum()
    }

    pub fn active_connections(&self) -> i64 {
        self.active_connections.0.load(Ordering::Relaxed)
    }

    /// Renders all metrics in Prometheus text exposition format (version 0.0.4).
    pub fn render_prometheus(&self) -> String {
        let agg = self.aggregate();
        let mut out = String::with_capacity(768);
        let _ = writeln!(
            out,
            "# HELP dprx_requests_total Total HTTP requests received.\n\
             # TYPE dprx_requests_total counter\n\
             dprx_requests_total {}",
            agg.requests_total
        );
        let _ = writeln!(
            out,
            "# HELP dprx_responses_total HTTP responses grouped by status class.\n\
             # TYPE dprx_responses_total counter\n\
             dprx_responses_total{{class=\"2xx\"}} {}\n\
             dprx_responses_total{{class=\"4xx\"}} {}\n\
             dprx_responses_total{{class=\"5xx\"}} {}",
            agg.requests_2xx, agg.requests_4xx, agg.requests_5xx,
        );
        let _ = writeln!(
            out,
            "# HELP dprx_upstream_errors_total Upstream connection or protocol errors.\n\
             # TYPE dprx_upstream_errors_total counter\n\
             dprx_upstream_errors_total {}",
            agg.upstream_errors_total
        );
        let _ = writeln!(
            out,
            "# HELP dprx_upstream_timeouts_total Upstream requests that exceeded request_timeout_ms.\n\
             # TYPE dprx_upstream_timeouts_total counter\n\
             dprx_upstream_timeouts_total {}",
            agg.upstream_timeouts_total
        );
        let _ = writeln!(
            out,
            "# HELP dprx_active_connections Currently open client TCP connections.\n\
             # TYPE dprx_active_connections gauge\n\
             dprx_active_connections {}",
            self.active_connections.0.load(Ordering::Relaxed).max(0)
        );
        let _ = writeln!(
            out,
            "# HELP dprx_upgrades_total Total HTTP 101 upgraded connections bridged.\n\
             # TYPE dprx_upgrades_total counter\n\
             dprx_upgrades_total {}",
            agg.upgrades_total
        );
        let _ = writeln!(
            out,
            "# HELP dprx_config_reloads_total Successful SIGHUP hot configuration reloads.\n\
             # TYPE dprx_config_reloads_total counter\n\
             dprx_config_reloads_total {}",
            self.config_reloads_total.0.load(Ordering::Relaxed)
        );
        out
    }
}

/// Spawns the optional HTTP server exposing `/metrics` and `/healthz`.
pub fn spawn_metrics_server(
    addr: SocketAddr,
    metrics: Arc<Metrics>,
    shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let listener = match TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => {
                error!(addr = %addr, error = %e, "failed to bind metrics server");
                return;
            }
        };
        info!(addr = %addr, "metrics server listening (/metrics, /healthz)");
        serve_metrics_listener(listener, metrics, shutdown_rx).await;
    })
}

/// Serves `/metrics` and `/healthz` on an already-bound `TcpListener` until shutdown.
pub async fn serve_metrics_listener(
    listener: TcpListener,
    metrics: Arc<Metrics>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        error!(error = %e, "metrics accept error");
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let metrics = Arc::clone(&metrics);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let metrics = Arc::clone(&metrics);
                        async move {
                            let resp = match req.uri().path() {
                                "/metrics" => Response::builder()
                                    .status(StatusCode::OK)
                                    .header(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")
                                    .body(Full::new(Bytes::from(metrics.render_prometheus()))),
                                "/healthz" => Response::builder()
                                    .status(StatusCode::OK)
                                    .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                                    .body(Full::new(Bytes::from_static(b"ok\n"))),
                                _ => Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                                    .body(Full::new(Bytes::from_static(b"not found\n"))),
                            };
                            match resp {
                                Ok(r) => Ok::<_, std::convert::Infallible>(r),
                                Err(_) => Ok(Response::new(Full::new(Bytes::from_static(b"internal error\n")))),
                            }
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(io, service)
                        .await;
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharded_metrics_aggregate_accurately_across_threads() {
        let metrics = Metrics::new();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let m = Arc::clone(&metrics);
                std::thread::spawn(move || {
                    for _ in 0..500 {
                        m.inc_requests();
                        m.record_status(StatusCode::OK);
                    }
                    m.inc_upstream_errors();
                })
            })
            .collect();

        for t in threads {
            t.join().expect("thread join");
        }

        assert_eq!(metrics.requests_total(), 4000);
        let rendered = metrics.render_prometheus();
        assert!(rendered.contains("dprx_requests_total 4000"));
        assert!(rendered.contains("dprx_responses_total{class=\"2xx\"} 4000"));
        assert!(rendered.contains("dprx_upstream_errors_total 8"));
    }
}
