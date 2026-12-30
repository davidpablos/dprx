//! Lock-free Round Robin load balancer backed by an `AtomicUsize` cursor.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Backend, LoadBalancer, PassiveHealthPolicy, Selection};

/// Distributes requests evenly across available backends without locks.
pub struct RoundRobin {
    backends: Vec<Arc<Backend>>,
    cursor: AtomicUsize,
    passive: PassiveHealthPolicy,
}

impl RoundRobin {
    pub fn new(backends: Vec<Arc<Backend>>, passive: PassiveHealthPolicy) -> Self {
        Self {
            backends,
            cursor: AtomicUsize::new(0),
            passive,
        }
    }
}

impl LoadBalancer for RoundRobin {
    #[inline]
    fn select(&self) -> Option<Selection> {
        let len = self.backends.len();
        if len == 0 {
            return None;
        }
        let start = self.cursor.fetch_add(1, Ordering::Relaxed);
        for offset in 0..len {
            let idx = (start.wrapping_add(offset)) % len;
            let backend = &self.backends[idx];
            if backend.is_available() {
                return Some(Selection::untracked(Arc::clone(backend)));
            }
        }
        None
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
    fn cycles_evenly_and_skips_unhealthy() {
        let b0 = Backend::new("127.0.0.1:1".into(), 1).expect("b0");
        let b1 = Backend::new("127.0.0.1:2".into(), 1).expect("b1");
        let b2 = Backend::new("127.0.0.1:3".into(), 1).expect("b2");
        let rr = RoundRobin::new(
            vec![Arc::clone(&b0), Arc::clone(&b1), Arc::clone(&b2)],
            PassiveHealthPolicy {
                max_fails: 3,
                fail_timeout_ms: 1000,
            },
        );

        let picks: Vec<String> = (0..6)
            .map(|_| rr.select().expect("pick").backend().address.clone())
            .collect();
        assert_eq!(
            picks,
            vec![
                "127.0.0.1:1",
                "127.0.0.1:2",
                "127.0.0.1:3",
                "127.0.0.1:1",
                "127.0.0.1:2",
                "127.0.0.1:3",
            ]
        );

        b1.set_active_healthy(false);
        let picks: Vec<String> = (0..4)
            .map(|_| rr.select().expect("pick").backend().address.clone())
            .collect();
        assert!(!picks.iter().any(|p| p == "127.0.0.1:2"));
    }
}
