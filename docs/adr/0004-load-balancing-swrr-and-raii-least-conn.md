# ADR 0004: Precomputed Lock-Free Smooth WRR and RAII Least Connections

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Naive weighted round robin (sending `w` consecutive requests to the same backend before moving on) creates harmful traffic bursts. Meanwhile, a `least_connections` balancer that decrements its counter manually after reading a response leaks counts whenever a client cancels mid-flight (panic, timeout, or TCP disconnect).

## Decision

1. **Smooth Weighted Round Robin (exact Nginx algorithm):**
   - When the sum of weights is `<= 4096`, the exact periodic SWRR cycle is precomputed at startup into a `Vec<usize>` (e.g. weights `(5, 1, 1)` yield `[A, A, B, A, C, A, A]`).
   - When backends are healthy, selection is **completely lock-free**: a single `AtomicUsize::fetch_add(1, Ordering::Relaxed)` indexes the precomputed table.
   - If the selected backend is unhealthy (or total weight exceeds `4096`), selection falls back to dynamic SWRR guarded by a `Mutex` over healthy targets.
2. **Least Connections with RAII guard (`Selection::tracked`):**
   - Acquiring a backend increments `active_conns`.
   - The `Selection` travels inside `TrackedIncoming` (for streaming responses) or inside the `101 Upgrade` tunnel task.
   - `impl Drop for Selection` decrements `active_conns` unconditionally, even if Tokio cancels the future on client disconnect.
3. **Hybrid health checks:**
   - *Passive:* `passive_max_fails` consecutive failures evict a backend for `passive_fail_timeout_secs`, after which it re-enters in half-open mode.
   - *Active:* periodic background task probing an HTTP endpoint (`/health`) with configurable healthy/unhealthy thresholds.

## Alternatives Considered

- **Dynamic SWRR always behind a `Mutex`:** introduces cross-thread contention on every request even when all backends are healthy.
- **Manual decrement counters for `least_connections`:** prone to silent leaks on error or async cancellation paths.

## Consequences

- **Positive:** Nginx-identical traffic smoothing with `O(1)` lock-free cost on the happy path and leak-free active connection accounting.
- **Negative:** upstreams whose total weights exceed `4096` use the `Mutex`-guarded dynamic path.
