# ADR 0005: Dual Runtime Mode (`multi-thread` vs `thread-per-core`)

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Rust proxies typically run on Tokio's multi-threaded work-stealing scheduler. While well-balanced for heterogeneous workloads, under synthetic micro-requests at very high RPS there can be contention in the shared task queue and the shared upstream keep-alive connection pool.

Nginx, by contrast, runs a shared-nothing event-loop-per-process model: each worker accepts its own connections via `SO_REUSEPORT` and owns its own upstream socket pool without sharing mutable state.

## Decision

Support both execution models in the same binary via `--runtime`:

- **`multi-thread` (default):** a single Tokio multi-threaded runtime with `worker_threads(N)` and a shared `hyper-util` client pool. Best for mixed workloads and maximum keep-alive reuse when there are few clients per core.
- **`thread-per-core`:** `N` independent OS threads, each owning:
  - Its own `tokio::runtime::Builder::new_current_thread()` runtime.
  - Its own `SO_REUSEPORT` listening sockets.
  - Its own **thread-local** `ProxyClient` pool (zero cross-core contention).
  - Lock-free reads from the same `Arc<ArcSwap<AppState>>` managed by a lightweight coordinator for signals and metrics.

## Alternatives Considered

- **`multi-thread` only:** would prevent measuring and leveraging shared-nothing isolation against Nginx.
- **`thread-per-core` only:** if clients hold few long-lived connections or traffic is skewed, some cores can idle while others saturate.

## Consequences

- **Positive:** lets operators choose the optimal model per workload and compare both directly against Nginx in the benchmark suite.
- **Negative:** in `thread-per-core`, each thread maintains its own upstream pool, so the global maximum idle connections per host is `workers * max_idle_per_host`.
