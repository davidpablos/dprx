# ADR 0003: Lock-Free Hot Reload with `ArcSwap` and `SIGHUP`

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

A reverse proxy should allow changing routes, upstreams, or weights without dropping active connections or restarting the process. If the routing table and load balancers sit behind `std::sync::RwLock` or `tokio::sync::RwLock`, **every incoming request** touches the shared reader atomic counter on the same lock, causing cache-line bouncing across cores on multi-core hosts.

## Decision

Wrap all executable configuration (`Router`, load balancers, `request_timeout`, `add_forwarded_headers`, and the active health-checker shutdown channel) inside an immutable `AppState` snapshot stored in `Arc<ArcSwap<AppState>>`:

1. **Hot-path reads:** `let snapshot = state.load();` — lock-free, no write contention, and no writer starvation.
2. **Atomic reload on `SIGHUP`:**
   - Read and parse the updated `dprx.toml`.
   - Run `Config::validate()`. On failure, log the error and leave the previous snapshot intact.
   - Build the new `AppState` (including its active health-check tasks).
   - Call `state.store(Arc::new(new_state))`.
3. **Automatic cleanup on `Drop`:** when the last in-flight request releases its reference to the old `AppState`, `impl Drop` sends `true` on `watch::Sender<bool>` to shut down obsolete health checkers cleanly.

## Alternatives Considered

- **`RwLock<AppState>`:** measurable cache-line contention at high RPS (>100k req/s) across multiple cores.
- **Process restart with socket passing (`SCM_RIGHTS`):** great for zero-downtime binary upgrades, but unnecessarily complex for configuration reloads alone.

## Consequences

- **Positive:** atomic reloads with zero p99 latency impact, no possibility of torn state mid-reload, and clean shutdown of background tasks.
- **Negative:** old and new snapshots coexist briefly in RAM during a reload (negligible for proxy configurations).
