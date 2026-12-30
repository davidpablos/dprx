//! Load balancing traits, backend state management, and passive/active health tracking.
//!
//! # Hot-path design choices
//!
//! 1. **Cache-line separation:** read-only metadata (`authority`, `host_header`, `address`,
//!    `weight`) lives separately from mutable atomic state (`BackendState`), which is
//!    aligned to 64 bytes to prevent false sharing across CPU cores.
//! 2. **Read-before-write in [`Backend::record_success`]:** on healthy traffic, calling
//!    `store(0)` unconditionally dirties the cache line on every request across all cores.
//!    Checking `load() != 0` first turns healthy requests into pure shared L1 cache reads.
//! 3. **Optional RAII connection tracking in [`Selection`]:** `RoundRobin` and
//!    `SmoothWeightedRoundRobin` return [`Selection::untracked`] (zero `active_conns` atomic
//!    RMWs), while `LeastConnections` returns [`Selection::tracked`], incrementing on acquire
//!    and decrementing automatically on `Drop` — even on cancelled async futures.

pub mod health;
pub mod least_conn;
pub mod round_robin;
pub mod smooth_wrr;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use http::HeaderValue;
use http::uri::Authority;

use crate::config::{Algorithm, UpstreamConfig};

use self::least_conn::LeastConnections;
use self::round_robin::RoundRobin;
use self::smooth_wrr::SmoothWeightedRoundRobin;

/// Mutable atomic health and concurrency state isolated on its own 64-byte cache line.
#[repr(align(64))]
struct BackendState {
    healthy: AtomicBool,
    active_conns: AtomicUsize,
    consecutive_fails: AtomicU32,
    unhealthy_until_ms: AtomicU64,
}

/// Represents a single upstream target server and its runtime health state.
pub struct Backend {
    /// Pre-parsed URI authority used when rewriting outgoing request URIs.
    pub authority: Authority,
    /// Pre-validated HTTP `Host` header value (cloned cheaply via `Bytes` refcount).
    pub host_header: HeaderValue,
    /// Original target address string (used in logs and error context).
    pub address: String,
    /// Configured weight for Weighted Round Robin balancing.
    pub weight: u32,
    state: BackendState,
}

impl Backend {
    pub fn new(address: String, weight: u32) -> Result<Arc<Self>> {
        let authority: Authority = address
            .parse()
            .with_context(|| format!("invalid backend authority '{address}'"))?;
        let host_header = HeaderValue::from_str(&address)
            .with_context(|| format!("invalid backend Host header '{address}'"))?;
        Ok(Arc::new(Self {
            authority,
            host_header,
            address,
            weight,
            state: BackendState {
                healthy: AtomicBool::new(true),
                active_conns: AtomicUsize::new(0),
                consecutive_fails: AtomicU32::new(0),
                unhealthy_until_ms: AtomicU64::new(0),
            },
        }))
    }

    #[inline]
    pub fn active_conns(&self) -> usize {
        self.state.active_conns.load(Ordering::Relaxed)
    }

    /// Returns whether this backend is eligible to receive traffic.
    /// Backends evicted passively are automatically re-admitted after `unhealthy_until_ms`.
    #[inline]
    pub fn is_available(&self) -> bool {
        if !self.state.healthy.load(Ordering::Relaxed) {
            return false;
        }
        let until = self.state.unhealthy_until_ms.load(Ordering::Relaxed);
        if until == 0 {
            return true;
        }
        if now_ms() >= until {
            // Half-open recovery: clear cooldown window and allow traffic to probe again.
            self.state.unhealthy_until_ms.store(0, Ordering::Relaxed);
            self.state.consecutive_fails.store(0, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    #[inline]
    pub fn set_active_healthy(&self, healthy: bool) {
        self.state.healthy.store(healthy, Ordering::Relaxed);
        if healthy {
            self.state.consecutive_fails.store(0, Ordering::Relaxed);
            self.state.unhealthy_until_ms.store(0, Ordering::Relaxed);
        }
    }

    /// Records a successful upstream response using read-before-write to avoid
    /// cross-core cache-line invalidation on the healthy fast path.
    #[inline]
    pub fn record_success(&self) {
        if self.state.consecutive_fails.load(Ordering::Relaxed) != 0 {
            self.state.consecutive_fails.store(0, Ordering::Relaxed);
        }
        if self.state.unhealthy_until_ms.load(Ordering::Relaxed) != 0 {
            self.state.unhealthy_until_ms.store(0, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_failure(&self, max_fails: u32, fail_timeout_ms: u64) {
        if max_fails == 0 || fail_timeout_ms == 0 {
            return;
        }
        let fails = self.state.consecutive_fails.fetch_add(1, Ordering::Relaxed) + 1;
        if fails >= max_fails {
            let until = now_ms().saturating_add(fail_timeout_ms);
            self.state
                .unhealthy_until_ms
                .store(until, Ordering::Relaxed);
            self.state.consecutive_fails.store(0, Ordering::Relaxed);
        }
    }
}

/// Handle returned by [`LoadBalancer::select`] holding a single `Arc<Backend>`.
///
/// When created via [`Selection::tracked`], dropping this handle automatically decrements
/// `active_conns` (RAII), guaranteeing leak-free accounting even if a request future is
/// cancelled mid-flight. Algorithms that do not inspect `active_conns` use
/// [`Selection::untracked`] to avoid unnecessary atomic RMW overhead.
pub struct Selection {
    backend: Arc<Backend>,
    tracked: bool,
}

impl Selection {
    /// Creates an untracked selection (zero `active_conns` atomic overhead).
    #[inline]
    pub fn untracked(backend: Arc<Backend>) -> Self {
        Self {
            backend,
            tracked: false,
        }
    }

    /// Creates a tracked selection that increments `active_conns` until dropped.
    #[inline]
    pub fn tracked(backend: Arc<Backend>) -> Self {
        backend.state.active_conns.fetch_add(1, Ordering::Relaxed);
        Self {
            backend,
            tracked: true,
        }
    }

    #[inline]
    pub fn backend(&self) -> &Backend {
        &self.backend
    }
}

impl Drop for Selection {
    #[inline]
    fn drop(&mut self) {
        if self.tracked {
            self.backend
                .state
                .active_conns
                .fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Strategy trait implemented by all load balancing algorithms.
pub trait LoadBalancer: Send + Sync {
    fn select(&self) -> Option<Selection>;
    fn backends(&self) -> &[Arc<Backend>];
    fn record_success(&self, backend: &Backend);
    fn record_failure(&self, backend: &Backend);
}

#[derive(Debug, Clone, Copy)]
pub struct PassiveHealthPolicy {
    pub max_fails: u32,
    pub fail_timeout_ms: u64,
}

impl PassiveHealthPolicy {
    pub fn from_config(cfg: &UpstreamConfig) -> Self {
        Self {
            max_fails: cfg.passive_max_fails,
            fail_timeout_ms: Duration::from_secs(cfg.passive_fail_timeout_secs).as_millis() as u64,
        }
    }
}

/// Constructs the configured [`LoadBalancer`] implementation for an upstream pool.
pub fn build_balancer(cfg: &UpstreamConfig) -> Result<Arc<dyn LoadBalancer>> {
    let mut backends = Vec::with_capacity(cfg.targets.len());
    for target in &cfg.targets {
        backends.push(Backend::new(target.address.clone(), target.weight)?);
    }
    let passive = PassiveHealthPolicy::from_config(cfg);

    let lb: Arc<dyn LoadBalancer> = match cfg.algorithm {
        Algorithm::RoundRobin => Arc::new(RoundRobin::new(backends, passive)),
        Algorithm::WeightedRoundRobin => Arc::new(SmoothWeightedRoundRobin::new(backends, passive)),
        Algorithm::LeastConnections => Arc::new(LeastConnections::new(backends, passive)),
    };
    Ok(lb)
}

#[inline]
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_selection_decrements_on_drop_and_untracked_does_not() {
        let backend = Backend::new("127.0.0.1:9001".into(), 1).expect("backend");
        assert_eq!(backend.active_conns(), 0);
        {
            let _untracked = Selection::untracked(Arc::clone(&backend));
            assert_eq!(backend.active_conns(), 0);
            let _sel1 = Selection::tracked(Arc::clone(&backend));
            let _sel2 = Selection::tracked(Arc::clone(&backend));
            assert_eq!(backend.active_conns(), 2);
        }
        assert_eq!(backend.active_conns(), 0);
    }

    #[test]
    fn passive_failure_ejects_and_recovers() {
        let backend = Backend::new("127.0.0.1:9001".into(), 1).expect("backend");
        assert!(backend.is_available());
        backend.record_failure(2, 50);
        assert!(backend.is_available());
        backend.record_failure(2, 50);
        assert!(!backend.is_available());
        std::thread::sleep(Duration::from_millis(65));
        assert!(backend.is_available());
    }
}
