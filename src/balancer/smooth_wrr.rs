//! Exact Nginx Smooth Weighted Round Robin (SWRR) load balancer.
//!
//! When all backends are healthy and total weight `<= 4096`, `dprx` precomputes the
//! exact periodic SWRR schedule at startup so runtime selection is completely lock-free:
//! a single `AtomicUsize::fetch_add` indexes the schedule. When any backend is degraded
//! (or total weight exceeds 4096), it falls back to dynamic SWRR over healthy targets.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::{Backend, LoadBalancer, PassiveHealthPolicy, Selection};

/// Maximum total weight for which we precompute a lock-free exact Nginx SWRR schedule.
const MAX_PRECOMPUTED_PERIOD: usize = 4096;

/// Smooth Weighted Round Robin matching Nginx's exact interleaving sequence.
pub struct SmoothWeightedRoundRobin {
    backends: Vec<Arc<Backend>>,
    schedule: Option<Vec<usize>>,
    cursor: AtomicUsize,
    dynamic_state: Mutex<Vec<i64>>,
    passive: PassiveHealthPolicy,
}

impl SmoothWeightedRoundRobin {
    pub fn new(backends: Vec<Arc<Backend>>, passive: PassiveHealthPolicy) -> Self {
        let total_weight: u64 = backends.iter().map(|b| u64::from(b.weight)).sum();
        let schedule = if total_weight > 0 && (total_weight as usize) <= MAX_PRECOMPUTED_PERIOD {
            let weights: Vec<i64> = backends.iter().map(|b| i64::from(b.weight)).collect();
            Some(compute_swrr_schedule(&weights, total_weight as usize))
        } else {
            None
        };
        let len = backends.len();
        Self {
            backends,
            schedule,
            cursor: AtomicUsize::new(0),
            dynamic_state: Mutex::new(vec![0; len]),
            passive,
        }
    }

    fn select_dynamic(&self) -> Option<Selection> {
        let mut current = match self.dynamic_state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        let mut total_weight: i64 = 0;
        let mut best_idx: Option<usize> = None;
        let mut best_score = i64::MIN;

        for (idx, backend) in self.backends.iter().enumerate() {
            if !backend.is_available() {
                continue;
            }
            let w = i64::from(backend.weight);
            total_weight += w;
            current[idx] += w;
            if current[idx] > best_score {
                best_score = current[idx];
                best_idx = Some(idx);
            }
        }

        let idx = best_idx?;
        current[idx] -= total_weight;
        Some(Selection::untracked(Arc::clone(&self.backends[idx])))
    }
}

fn compute_swrr_schedule(weights: &[i64], period: usize) -> Vec<usize> {
    let mut current = vec![0i64; weights.len()];
    let total: i64 = weights.iter().sum();
    let mut schedule = Vec::with_capacity(period);

    for _ in 0..period {
        let mut best_idx = 0;
        let mut best_score = i64::MIN;
        for (idx, &w) in weights.iter().enumerate() {
            current[idx] += w;
            if current[idx] > best_score {
                best_score = current[idx];
                best_idx = idx;
            }
        }
        current[best_idx] -= total;
        schedule.push(best_idx);
    }

    schedule
}

impl LoadBalancer for SmoothWeightedRoundRobin {
    #[inline]
    fn select(&self) -> Option<Selection> {
        if self.backends.is_empty() {
            return None;
        }
        if let Some(schedule) = &self.schedule {
            let idx = schedule[self.cursor.fetch_add(1, Ordering::Relaxed) % schedule.len()];
            let backend = &self.backends[idx];
            if backend.is_available() {
                return Some(Selection::untracked(Arc::clone(backend)));
            }
        }
        self.select_dynamic()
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
    fn matches_exact_nginx_swrr_sequence() {
        let a = Backend::new("A:1".into(), 5).expect("a");
        let b = Backend::new("B:1".into(), 1).expect("b");
        let c = Backend::new("C:1".into(), 1).expect("c");
        let lb = SmoothWeightedRoundRobin::new(
            vec![a, b, c],
            PassiveHealthPolicy {
                max_fails: 3,
                fail_timeout_ms: 1000,
            },
        );

        let picks: Vec<String> = (0..14)
            .map(|_| lb.select().expect("pick").backend().address.clone())
            .collect();
        let expected = vec![
            "A:1", "A:1", "B:1", "A:1", "C:1", "A:1", "A:1", "A:1", "A:1", "B:1", "A:1", "C:1",
            "A:1", "A:1",
        ];
        assert_eq!(picks, expected);
    }

    #[test]
    fn dynamic_fallback_preserves_weights_when_backend_down() {
        let a = Backend::new("A:1".into(), 5).expect("a");
        let b = Backend::new("B:1".into(), 2).expect("b");
        let c = Backend::new("C:1".into(), 1).expect("c");
        a.set_active_healthy(false);

        let lb = SmoothWeightedRoundRobin::new(
            vec![a, b, c],
            PassiveHealthPolicy {
                max_fails: 3,
                fail_timeout_ms: 1000,
            },
        );

        let mut b_count = 0;
        let mut c_count = 0;
        for _ in 0..30 {
            match lb.select().expect("pick").backend().address.as_str() {
                "B:1" => b_count += 1,
                "C:1" => c_count += 1,
                other => panic!("unexpected backend {other}"),
            }
        }
        assert_eq!(b_count, 20);
        assert_eq!(c_count, 10);
    }
}
