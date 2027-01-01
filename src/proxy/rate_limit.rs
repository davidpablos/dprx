//! Sharded, bounded-memory per-IP rate limiter using the Generic Cell Rate Algorithm (GCRA).
//!
//! # Why GCRA?
//! GCRA is mathematically equivalent to a continuous token bucket but stores only a single
//! `u64` nanosecond timestamp (`tat_ns`: Theoretical Arrival Time) per IP instead of a token
//! count plus refill timestamp. Partitioning the table across 64 independent mutex shards
//! eliminates global contention on multi-core hosts, while per-shard capacity caps prevent
//! memory exhaustion under IP-spoofing floods.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use http::HeaderMap;

use crate::config::RateLimitConfig;

const NUM_SHARDS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitDecision {
    Allowed,
    /// Denied with recommended `Retry-After` delay in whole seconds (>= 1).
    Limited {
        retry_after_secs: u64,
    },
}

pub struct IpRateLimiter {
    shards: [Mutex<HashMap<IpAddr, u64>>; NUM_SHARDS],
    origin: Instant,
    emission_interval_ns: u64,
    burst_tolerance_ns: u64,
    max_entries_per_shard: usize,
    trust_forwarded_for: bool,
}

impl IpRateLimiter {
    pub fn from_config(cfg: &RateLimitConfig) -> Arc<Self> {
        let emission_interval_ns =
            ((1_000_000_000.0 / cfg.requests_per_second).round() as u64).max(1);
        let burst_tolerance_ns =
            emission_interval_ns.saturating_mul(u64::from(cfg.burst.saturating_sub(1)));
        let max_entries_per_shard = (cfg.max_tracked_ips / NUM_SHARDS).max(1);

        Arc::new(Self {
            shards: std::array::from_fn(|_| Mutex::new(HashMap::new())),
            origin: Instant::now(),
            emission_interval_ns,
            burst_tolerance_ns,
            max_entries_per_shard,
            trust_forwarded_for: cfg.trust_forwarded_for,
        })
    }

    /// Resolves the effective client IP (optionally honoring `X-Forwarded-For` when configured).
    #[inline]
    pub fn extract_client_ip(&self, peer_ip: IpAddr, headers: &HeaderMap) -> IpAddr {
        if self.trust_forwarded_for
            && let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
            && let Some(first) = xff.split(',').next()
            && let Ok(parsed) = first.trim().parse::<IpAddr>()
        {
            return parsed;
        }
        peer_ip
    }

    /// Evaluates whether `ip` is permitted to issue a request right now.
    #[inline]
    pub fn check(&self, ip: IpAddr) -> RateLimitDecision {
        let now_ns = self.origin.elapsed().as_nanos() as u64;
        self.check_at(ip, now_ns)
    }

    #[inline]
    fn check_at(&self, ip: IpAddr, now_ns: u64) -> RateLimitDecision {
        let shard_idx = shard_index(ip);
        let Ok(mut map) = self.shards[shard_idx].lock() else {
            // Fail open on mutex poison (should never happen since no panic occurs inside the lock).
            return RateLimitDecision::Allowed;
        };

        if !map.contains_key(&ip) && map.len() >= self.max_entries_per_shard {
            // First evict expired entries whose bucket is completely full again.
            map.retain(|_, &mut tat| tat > now_ns);
            // If still at capacity under flood, evict the entry with the smallest TAT.
            if map.len() >= self.max_entries_per_shard
                && let Some(victim) = map.iter().min_by_key(|(_, tat)| **tat).map(|(k, _)| *k)
            {
                map.remove(&victim);
            }
        }

        let tat = map.get(&ip).copied().unwrap_or(now_ns);
        let allow_at = tat.saturating_sub(self.burst_tolerance_ns);

        if now_ns < allow_at {
            let wait_ns = allow_at - now_ns;
            let retry_after_secs = wait_ns.div_ceil(1_000_000_000).max(1);
            return RateLimitDecision::Limited { retry_after_secs };
        }

        let new_tat = tat.max(now_ns).saturating_add(self.emission_interval_ns);
        map.insert(ip, new_tat);
        RateLimitDecision::Allowed
    }
}

#[inline]
fn shard_index(ip: IpAddr) -> usize {
    let mut hasher = Fnv1aHasher(0xcbf2_9ce4_8422_2325);
    ip.hash(&mut hasher);
    (hasher.finish() as usize) & (NUM_SHARDS - 1)
}

struct Fnv1aHasher(u64);

impl Hasher for Fnv1aHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gcra_allows_burst_denies_excess_and_recovers() {
        let cfg = RateLimitConfig {
            requests_per_second: 10.0, // 100ms per token
            burst: 3,
            max_tracked_ips: 128,
            trust_forwarded_for: false,
        };
        let rl = IpRateLimiter::from_config(&cfg);
        let ip: IpAddr = "192.0.2.10".parse().unwrap();

        // Burst of 3 at t=0 succeeds.
        assert_eq!(rl.check_at(ip, 0), RateLimitDecision::Allowed);
        assert_eq!(rl.check_at(ip, 0), RateLimitDecision::Allowed);
        assert_eq!(rl.check_at(ip, 0), RateLimitDecision::Allowed);

        // 4th immediate request is denied with Retry-After >= 1s.
        assert_eq!(
            rl.check_at(ip, 0),
            RateLimitDecision::Limited {
                retry_after_secs: 1
            }
        );

        // After 100ms (1 emission interval), 1 request is allowed again.
        assert_eq!(rl.check_at(ip, 100_000_000), RateLimitDecision::Allowed);
        assert!(matches!(
            rl.check_at(ip, 100_000_000),
            RateLimitDecision::Limited { .. }
        ));

        // Different IP has an independent bucket.
        let other: IpAddr = "192.0.2.11".parse().unwrap();
        assert_eq!(rl.check_at(other, 0), RateLimitDecision::Allowed);
    }

    #[test]
    fn extracts_forwarded_ip_only_when_trusted() {
        let peer: IpAddr = "10.0.0.1".parse().unwrap();
        let mut hdrs = HeaderMap::new();
        hdrs.insert("x-forwarded-for", "203.0.113.5, 10.0.0.2".parse().unwrap());

        let untrusted = IpRateLimiter::from_config(&RateLimitConfig {
            requests_per_second: 10.0,
            burst: 1,
            max_tracked_ips: 64,
            trust_forwarded_for: false,
        });
        assert_eq!(untrusted.extract_client_ip(peer, &hdrs), peer);

        let trusted = IpRateLimiter::from_config(&RateLimitConfig {
            requests_per_second: 10.0,
            burst: 1,
            max_tracked_ips: 64,
            trust_forwarded_for: true,
        });
        assert_eq!(
            trusted.extract_client_ip(peer, &hdrs),
            "203.0.113.5".parse::<IpAddr>().unwrap()
        );
    }
}
