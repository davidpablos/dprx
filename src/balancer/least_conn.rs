//! Least Connections load balancer with rotating tie-breaker and RAII tracking.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Backend, LoadBalancer, PassiveHealthPolicy, Selection};

/// Selects the healthy backend with the fewest active in-flight requests/streams.
///
/// Uses a rotating `tie_breaker` cursor so equal-load backends receive balanced traffic
/// instead of herding onto index `0`. Returned [`Selection`]s are tracked via RAII so
/// `active_conns` is always decremented when the response finishes or is cancelled.
pub struct LeastConnections {
    backends: Vec<Arc<Backend>>,
    tie_breaker: AtomicUsize,
    passive: PassiveHealthPolicy,
}

impl LeastConnections {
    pub fn new(backends: Vec<Arc<Backend>>, passive: PassiveHealthPolicy) -> Self {
        Self {
            backends,
            tie_breaker: AtomicUsize::new(0),
            passive,
        }
    }
}

impl LoadBalancer for LeastConnections {
    #[inline]
    fn select(&self) -> Option<Selection> {
        let len = self.backends.len();
        if len == 0 {
            return None;
        }
        let start = self.tie_breaker.fetch_add(1, Ordering::Relaxed);
        let mut best: Option<&Arc<Backend>> = None;
        let mut best_conns = usize::MAX;

        for offset in 0..len {
            let idx = (start.wrapping_add(offset)) % len;
            let backend = &self.backends[idx];
            if !backend.is_available() {
                continue;
            }
            let conns = backend.active_conns();
            if conns < best_conns {
                best_conns = conns;
                best = Some(backend);
                if conns == 0 {
                    break;
                }
            }
        }

        best.map(|b| Selection::tracked(Arc::clone(b)))
    }

    fn backends(&self) -> &[Arc<Backend>] {
        &self.backends
    }

    #[inline]
    fn record_success(&self, backend: &Backend) {
        backend.record_success();
    }

    #[inline]
    fn record_failure(&self, backend: &Backend) {
        backend.record_failure(self.passive.max_fails, self.passive.fail_timeout_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_least_loaded_backend_and_recovers_on_drop() {
        let b0 = Backend::new("127.0.0.1:1".into(), 1).expect("b0");
        let b1 = Backend::new("127.0.0.1:2".into(), 1).expect("b1");
        let lb = LeastConnections::new(
            vec![b0, b1],
            PassiveHealthPolicy {
                max_fails: 3,
                fail_timeout_ms: 1000,
            },
        );

        let s1 = lb.select().expect("s1");
        let s2 = lb.select().expect("s2");
        assert_ne!(s1.backend().address, s2.backend().address);
        let addr1 = s1.backend().address.clone();
        drop(s1);

        let s3 = lb.select().expect("s3");
        assert_eq!(s3.backend().address, addr1);
    }
}
