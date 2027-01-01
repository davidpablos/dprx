//! Lock-free, cache-line-sharded Prometheus metrics, per-upstream counters, latency histograms,
//! and `/metrics` server.
//!
//! # Why sharding?
//!
//! On multi-core machines handling 200k+ req/s, incrementing a single shared `AtomicU64`
//! from every worker thread forces the CPU cache line to bounce constantly between L1
//! caches (MESI invalidation traffic). By assigning each thread its own 64-byte-aligned
//! `MetricsShard` (and matching `UpstreamMetricShard`), hot-path increments stay local to
//! the core's L1 cache. Scraping `/metrics` is rare (cold path), so summing across all
//! shards has negligible cost.

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::{Response, StatusCode, header};
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{error, info};

use crate::config::reload::{AppState, SharedState};

/// Number of cache-line-aligned metric shards (power of two for cheap indexing).
const NUM_SHARDS: usize = 16;

/// Upper bounds in microseconds for the Prometheus request duration histogram.
const LATENCY_BUCKETS_US: &[u64] = &[
    500,       // 0.0005s (0.5ms)
    1_000,     // 0.001s  (1ms)
    5_000,     // 0.005s  (5ms)
    10_000,    // 0.01s   (10ms)
    25_000,    // 0.025s  (25ms)
    50_000,    // 0.05s   (50ms)
    100_000,   // 0.1s    (100ms)
    250_000,   // 0.25s   (250ms)
    500_000,   // 0.5s    (500ms)
    1_000_000, // 1.0s    (1s)
];

const LATENCY_BUCKET_LABELS: &[&str] = &[
    "0.0005", "0.001", "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1",
];

const NUM_HIST_BUCKETS: usize = 11; // 10 finite bounds + +Inf

static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Each OS worker thread gets a fixed shard index on first access.
    static THREAD_SHARD: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) % NUM_SHARDS;
}

/// Aligns the wrapped value to a 64-byte cache line to prevent false sharing.
#[repr(align(64))]
#[derive(Default)]
struct CachePadded<T>(T);

/// Per-shard request, error, and latency histogram counters isolated on 64-byte cache lines.
#[repr(align(64))]
struct MetricsShard {
    requests_total: AtomicU64,
    requests_2xx: AtomicU64,
    requests_4xx: AtomicU64,
    requests_5xx: AtomicU64,
    upstream_errors_total: AtomicU64,
    upstream_timeouts_total: AtomicU64,
    retries_total: AtomicU64,
    rejected_connections_total: AtomicU64,
    rate_limited_total: AtomicU64,
    compressed_responses_total: AtomicU64,
    upgrades_total: AtomicU64,
    tls_handshakes_total: AtomicU64,
    tls_handshake_errors_total: AtomicU64,
    latency_buckets: [AtomicU64; NUM_HIST_BUCKETS],
    latency_sum_us: AtomicU64,
    latency_count: AtomicU64,
}

impl Default for MetricsShard {
    fn default() -> Self {
        Self {
            requests_total: AtomicU64::new(0),
            requests_2xx: AtomicU64::new(0),
            requests_4xx: AtomicU64::new(0),
            requests_5xx: AtomicU64::new(0),
            upstream_errors_total: AtomicU64::new(0),
            upstream_timeouts_total: AtomicU64::new(0),
            retries_total: AtomicU64::new(0),
            rejected_connections_total: AtomicU64::new(0),
            rate_limited_total: AtomicU64::new(0),
            compressed_responses_total: AtomicU64::new(0),
            upgrades_total: AtomicU64::new(0),
            tls_handshakes_total: AtomicU64::new(0),
            tls_handshake_errors_total: AtomicU64::new(0),
            latency_buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            latency_sum_us: AtomicU64::new(0),
            latency_count: AtomicU64::new(0),
        }
    }
}

/// Per-shard counters for a single named upstream pool, aligned to 64-byte cache lines.
#[repr(align(64))]
#[derive(Default)]
struct UpstreamMetricShard {
    requests_total: AtomicU64,
    responses_2xx: AtomicU64,
    responses_4xx: AtomicU64,
    responses_5xx: AtomicU64,
    errors_total: AtomicU64,
    timeouts_total: AtomicU64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct UpstreamMetricsSnapshot {
    pub requests_total: u64,
    pub responses_2xx: u64,
    pub responses_4xx: u64,
    pub responses_5xx: u64,
    pub errors_total: u64,
    pub timeouts_total: u64,
}

/// Lock-free, cache-line-sharded metrics attached directly to each upstream pool.
///
/// Storing an `Arc<UpstreamMetrics>` directly on `CompiledRoute` eliminates any `HashMap`
/// lookup or string hashing on the hot path while keeping counters alive across `SIGHUP` reloads.
pub struct UpstreamMetrics {
    shards: [UpstreamMetricShard; NUM_SHARDS],
}

impl Default for UpstreamMetrics {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| UpstreamMetricShard::default()),
        }
    }
}

impl UpstreamMetrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    #[inline]
    fn current_shard(&self) -> &UpstreamMetricShard {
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
            shard.responses_2xx.fetch_add(1, Ordering::Relaxed);
        } else if (400..500).contains(&code) {
            shard.responses_4xx.fetch_add(1, Ordering::Relaxed);
        } else if code >= 500 {
            shard.responses_5xx.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn inc_errors(&self) {
        self.current_shard()
            .errors_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_timeouts(&self) {
        self.current_shard()
            .timeouts_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> UpstreamMetricsSnapshot {
        let mut snap = UpstreamMetricsSnapshot::default();
        for shard in &self.shards {
            snap.requests_total += shard.requests_total.load(Ordering::Relaxed);
            snap.responses_2xx += shard.responses_2xx.load(Ordering::Relaxed);
            snap.responses_4xx += shard.responses_4xx.load(Ordering::Relaxed);
            snap.responses_5xx += shard.responses_5xx.load(Ordering::Relaxed);
            snap.errors_total += shard.errors_total.load(Ordering::Relaxed);
            snap.timeouts_total += shard.timeouts_total.load(Ordering::Relaxed);
        }
        snap
    }
}

/// Global proxy metrics container shared across all worker threads via `Arc`.
pub struct Metrics {
    shards: [MetricsShard; NUM_SHARDS],
    active_connections: CachePadded<AtomicI64>,
    config_reloads_total: CachePadded<AtomicU64>,
    acme_cert_renewals_total: CachePadded<AtomicU64>,
    /// Gates `Instant::now()` latency sampling so benchmarks without `/metrics` pay zero timer overhead.
    latency_enabled: AtomicBool,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| MetricsShard::default()),
            active_connections: CachePadded(AtomicI64::new(0)),
            config_reloads_total: CachePadded(AtomicU64::new(0)),
            acme_cert_renewals_total: CachePadded(AtomicU64::new(0)),
            latency_enabled: AtomicBool::new(false),
        }
    }
}

/// RAII guard that increments `active_connections` on creation and decrements on `Drop`.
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
    retries_total: u64,
    rejected_connections_total: u64,
    rate_limited_total: u64,
    compressed_responses_total: u64,
    upgrades_total: u64,
    tls_handshakes_total: u64,
    tls_handshake_errors_total: u64,
    latency_buckets: [u64; NUM_HIST_BUCKETS],
    latency_sum_us: u64,
    latency_count: u64,
}

impl Metrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn with_latency_histogram(enabled: bool) -> Arc<Self> {
        let m = Self::default();
        m.latency_enabled.store(enabled, Ordering::Relaxed);
        Arc::new(m)
    }

    #[inline]
    pub fn latency_enabled(&self) -> bool {
        self.latency_enabled.load(Ordering::Relaxed)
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
    pub fn record_latency(&self, duration: Duration) {
        let us = duration.as_micros() as u64;
        let shard = self.current_shard();
        let idx = LATENCY_BUCKETS_US
            .iter()
            .position(|&bound| us <= bound)
            .unwrap_or(LATENCY_BUCKETS_US.len());
        shard.latency_buckets[idx].fetch_add(1, Ordering::Relaxed);
        shard.latency_sum_us.fetch_add(us, Ordering::Relaxed);
        shard.latency_count.fetch_add(1, Ordering::Relaxed);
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
    pub fn inc_retries(&self) {
        self.current_shard()
            .retries_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_rejected_connections(&self) {
        self.current_shard()
            .rejected_connections_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_rate_limited(&self) {
        self.current_shard()
            .rate_limited_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_compressed_responses(&self) {
        self.current_shard()
            .compressed_responses_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_upgrades(&self) {
        self.current_shard()
            .upgrades_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_tls_handshakes(&self) {
        self.current_shard()
            .tls_handshakes_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_tls_handshake_errors(&self) {
        self.current_shard()
            .tls_handshake_errors_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_config_reloads(&self) {
        self.config_reloads_total.0.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_acme_renewals(&self) {
        self.acme_cert_renewals_total
            .0
            .fetch_add(1, Ordering::Relaxed);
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
            total.retries_total += shard.retries_total.load(Ordering::Relaxed);
            total.rejected_connections_total +=
                shard.rejected_connections_total.load(Ordering::Relaxed);
            total.rate_limited_total += shard.rate_limited_total.load(Ordering::Relaxed);
            total.compressed_responses_total +=
                shard.compressed_responses_total.load(Ordering::Relaxed);
            total.upgrades_total += shard.upgrades_total.load(Ordering::Relaxed);
            total.tls_handshakes_total += shard.tls_handshakes_total.load(Ordering::Relaxed);
            total.tls_handshake_errors_total +=
                shard.tls_handshake_errors_total.load(Ordering::Relaxed);
            for (dst, src) in total
                .latency_buckets
                .iter_mut()
                .zip(shard.latency_buckets.iter())
            {
                *dst += src.load(Ordering::Relaxed);
            }
            total.latency_sum_us += shard.latency_sum_us.load(Ordering::Relaxed);
            total.latency_count += shard.latency_count.load(Ordering::Relaxed);
        }
        total
    }

    pub fn requests_total(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.requests_total.load(Ordering::Relaxed))
            .sum()
    }

    pub fn rejected_connections_total(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.rejected_connections_total.load(Ordering::Relaxed))
            .sum()
    }

    pub fn rate_limited_total(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.rate_limited_total.load(Ordering::Relaxed))
            .sum()
    }

    pub fn compressed_responses_total(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.compressed_responses_total.load(Ordering::Relaxed))
            .sum()
    }

    pub fn retries_total(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.retries_total.load(Ordering::Relaxed))
            .sum()
    }

    pub fn acme_cert_renewals_total(&self) -> u64 {
        self.acme_cert_renewals_total.0.load(Ordering::Relaxed)
    }

    pub fn active_connections(&self) -> i64 {
        self.active_connections.0.load(Ordering::Relaxed)
    }

    /// Renders global metrics in Prometheus text exposition format (version 0.0.4).
    pub fn render_prometheus(&self) -> String {
        self.render_prometheus_with_state(None)
    }

    /// Renders global and per-upstream metrics in Prometheus text exposition format (version 0.0.4).
    pub fn render_prometheus_with_state(&self, state: Option<&AppState>) -> String {
        let agg = self.aggregate();
        let mut out = String::with_capacity(2048);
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
            "# HELP dprx_retries_total Idempotent failover retries performed across upstream targets.\n\
             # TYPE dprx_retries_total counter\n\
             dprx_retries_total {}",
            agg.retries_total
        );
        let _ = writeln!(
            out,
            "# HELP dprx_rejected_connections_total Client connections rejected by max_connections.\n\
             # TYPE dprx_rejected_connections_total counter\n\
             dprx_rejected_connections_total {}",
            agg.rejected_connections_total
        );
        let _ = writeln!(
            out,
            "# HELP dprx_rate_limited_total Requests rejected with 429 by per-IP rate limiting.\n\
             # TYPE dprx_rate_limited_total counter\n\
             dprx_rate_limited_total {}",
            agg.rate_limited_total
        );
        let _ = writeln!(
            out,
            "# HELP dprx_compressed_responses_total Responses dynamically compressed in streaming mode.\n\
             # TYPE dprx_compressed_responses_total counter\n\
             dprx_compressed_responses_total {}",
            agg.compressed_responses_total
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
            "# HELP dprx_tls_handshakes_total Successful TLS handshakes completed.\n\
             # TYPE dprx_tls_handshakes_total counter\n\
             dprx_tls_handshakes_total {}",
            agg.tls_handshakes_total
        );
        let _ = writeln!(
            out,
            "# HELP dprx_tls_handshake_errors_total Failed TLS handshakes.\n\
             # TYPE dprx_tls_handshake_errors_total counter\n\
             dprx_tls_handshake_errors_total {}",
            agg.tls_handshake_errors_total
        );
        let _ = writeln!(
            out,
            "# HELP dprx_acme_cert_renewals_total Certificates issued or renewed via ACME.\n\
             # TYPE dprx_acme_cert_renewals_total counter\n\
             dprx_acme_cert_renewals_total {}",
            self.acme_cert_renewals_total.0.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "# HELP dprx_config_reloads_total Successful SIGHUP hot configuration reloads.\n\
             # TYPE dprx_config_reloads_total counter\n\
             dprx_config_reloads_total {}",
            self.config_reloads_total.0.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dprx_request_duration_seconds End-to-end upstream response header latency.\n\
             # TYPE dprx_request_duration_seconds histogram"
        );
        let mut cumulative = 0u64;
        for (idx, label) in LATENCY_BUCKET_LABELS.iter().enumerate() {
            cumulative += agg.latency_buckets[idx];
            let _ = writeln!(
                out,
                "dprx_request_duration_seconds_bucket{{le=\"{label}\"}} {cumulative}"
            );
        }
        cumulative += agg.latency_buckets[LATENCY_BUCKETS_US.len()];
        let _ = writeln!(
            out,
            "dprx_request_duration_seconds_bucket{{le=\"+Inf\"}} {cumulative}\n\
             dprx_request_duration_seconds_sum {:.6}\n\
             dprx_request_duration_seconds_count {}",
            agg.latency_sum_us as f64 / 1_000_000.0,
            agg.latency_count
        );

        if let Some(app_state) = state
            && !app_state.upstreams.is_empty()
        {
            let mut entries: Vec<_> = app_state.upstreams.iter().collect();
            entries.sort_by_key(|(a, _)| *a);

            let _ = writeln!(
                out,
                "# HELP dprx_upstream_requests_total Total requests routed to each upstream.\n\
                 # TYPE dprx_upstream_requests_total counter"
            );
            for (name, entry) in &entries {
                let label = escape_label(name);
                let snap = entry.metrics.snapshot();
                let _ = writeln!(
                    out,
                    "dprx_upstream_requests_total{{upstream=\"{label}\"}} {}",
                    snap.requests_total
                );
            }

            let _ = writeln!(
                out,
                "# HELP dprx_upstream_responses_total Responses per upstream and HTTP status class.\n\
                 # TYPE dprx_upstream_responses_total counter"
            );
            for (name, entry) in &entries {
                let label = escape_label(name);
                let snap = entry.metrics.snapshot();
                let _ = writeln!(
                    out,
                    "dprx_upstream_responses_total{{upstream=\"{label}\",class=\"2xx\"}} {}\n\
                     dprx_upstream_responses_total{{upstream=\"{label}\",class=\"4xx\"}} {}\n\
                     dprx_upstream_responses_total{{upstream=\"{label}\",class=\"5xx\"}} {}",
                    snap.responses_2xx, snap.responses_4xx, snap.responses_5xx
                );
            }

            let _ = writeln!(
                out,
                "# HELP dprx_upstream_pool_errors_total Upstream connection/protocol errors per upstream.\n\
                 # TYPE dprx_upstream_pool_errors_total counter"
            );
            for (name, entry) in &entries {
                let label = escape_label(name);
                let snap = entry.metrics.snapshot();
                let _ = writeln!(
                    out,
                    "dprx_upstream_pool_errors_total{{upstream=\"{label}\"}} {}",
                    snap.errors_total
                );
            }

            let _ = writeln!(
                out,
                "# HELP dprx_upstream_pool_timeouts_total Upstream timeouts per upstream.\n\
                 # TYPE dprx_upstream_pool_timeouts_total counter"
            );
            for (name, entry) in &entries {
                let label = escape_label(name);
                let snap = entry.metrics.snapshot();
                let _ = writeln!(
                    out,
                    "dprx_upstream_pool_timeouts_total{{upstream=\"{label}\"}} {}",
                    snap.timeouts_total
                );
            }

            let _ = writeln!(
                out,
                "# HELP dprx_upstream_healthy_backends Currently available backends per upstream.\n\
                 # TYPE dprx_upstream_healthy_backends gauge"
            );
            for (name, entry) in &entries {
                let label = escape_label(name);
                let healthy = entry
                    .balancer
                    .backends()
                    .iter()
                    .filter(|b| b.is_available())
                    .count();
                let _ = writeln!(
                    out,
                    "dprx_upstream_healthy_backends{{upstream=\"{label}\"}} {healthy}"
                );
            }

            let _ = writeln!(
                out,
                "# HELP dprx_upstream_total_backends Total configured backends per upstream.\n\
                 # TYPE dprx_upstream_total_backends gauge"
            );
            for (name, entry) in &entries {
                let label = escape_label(name);
                let total = entry.balancer.backends().len();
                let _ = writeln!(
                    out,
                    "dprx_upstream_total_backends{{upstream=\"{label}\"}} {total}"
                );
            }
        }

        out
    }
}

fn escape_label(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

/// Spawns the optional HTTP server exposing `/metrics` and `/healthz`.
pub fn spawn_metrics_server(
    addr: SocketAddr,
    metrics: Arc<Metrics>,
    state: Option<SharedState>,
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
        serve_metrics_listener(listener, metrics, state, shutdown_rx).await;
    })
}

/// Serves `/metrics` and `/healthz` on an already-bound `TcpListener` until shutdown.
pub async fn serve_metrics_listener(
    listener: TcpListener,
    metrics: Arc<Metrics>,
    state: Option<SharedState>,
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
                let state = state.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let metrics = Arc::clone(&metrics);
                        let state = state.clone();
                        async move {
                            let resp = match req.uri().path() {
                                "/metrics" => {
                                    let snap = state.as_ref().map(|s| s.load());
                                    let rendered = metrics.render_prometheus_with_state(
                                        snap.as_deref().map(|a| a.as_ref()),
                                    );
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")
                                        .body(Full::new(Bytes::from(rendered)))
                                }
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
        let metrics = Metrics::with_latency_histogram(true);
        let up_metrics = UpstreamMetrics::new();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let m = Arc::clone(&metrics);
                let um = Arc::clone(&up_metrics);
                std::thread::spawn(move || {
                    for _ in 0..500 {
                        m.inc_requests();
                        m.record_status(StatusCode::OK);
                        m.record_latency(Duration::from_micros(750));
                        um.inc_requests();
                        um.record_status(StatusCode::OK);
                    }
                    m.inc_upstream_errors();
                    um.inc_errors();
                })
            })
            .collect();

        for t in threads {
            t.join().expect("thread join");
        }

        assert_eq!(metrics.requests_total(), 4000);
        let up_snap = up_metrics.snapshot();
        assert_eq!(up_snap.requests_total, 4000);
        assert_eq!(up_snap.responses_2xx, 4000);
        assert_eq!(up_snap.errors_total, 8);

        let rendered = metrics.render_prometheus();
        assert!(rendered.contains("dprx_requests_total 4000"));
        assert!(rendered.contains("dprx_responses_total{class=\"2xx\"} 4000"));
        assert!(rendered.contains("dprx_upstream_errors_total 8"));
        assert!(rendered.contains("dprx_request_duration_seconds_bucket{le=\"0.0005\"} 0"));
        assert!(rendered.contains("dprx_request_duration_seconds_bucket{le=\"0.001\"} 4000"));
        assert!(rendered.contains("dprx_request_duration_seconds_count 4000"));
    }
}
