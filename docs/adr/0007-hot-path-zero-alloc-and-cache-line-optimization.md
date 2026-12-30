# ADR 0007: Hot-Path Optimizations (Zero-Alloc and Cache-Line Alignment)

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

The initial `dprx` v0.2.0 benchmark against `nginx:stable` (saved in `benches/results/baseline-v0.2.0.md`) was already strong (`195.7%` of Nginx on `64 KB` streaming, `110%` on `Connection: close`, `79–86%` on `128 B` micro-payloads, and `75–81%` on `lb-swrr-c256`).

Auditing the hot path uncovered several avoidable costs on multi-core hosts above 200k req/s:
1. **False sharing in `Metrics`:** all workers incremented the same `AtomicU64` counters on a single cache line.
2. **Unnecessary atomic writes in `Backend::record_success()`:** every healthy request issued two `store(0)` writes on the same cache line as `healthy` and `active_conns`, invalidating other cores' L1 caches (MESI traffic).
3. **Unneeded `active_conns` tracking:** `RoundRobin` and `SmoothWeightedRoundRobin` executed `fetch_add(1)` and `fetch_sub(1)` on every request even though they never inspect `active_conns`.
4. **Avoidable per-request allocations:**
   - `host_header.map(str::to_owned)` allocated a `String` on every request even without virtual hosts or `Forwarded` headers.
   - `build_upstream_uri` re-parsed `PathAndQuery` even when `strip_prefix == false`.
   - `strip_hop_by_hop` allocated a `Vec<HeaderName>` and removed headers by unvalidated `&str`.
   - `serve_listener` cloned 3 separate `Arc`s (`state`, `client`, `metrics`) instead of 1.
   - `prepare_upstream_request_headers` validated `HeaderValue::from_str(&backend.address)` on every request.

## Decision

Apply these clean, safe (`unsafe`-free) optimizations:

1. **16-shard cache-line-aligned `Metrics` (`#[repr(align(64))]`)** indexed via `thread_local!`. Aggregation only happens on `/metrics` scrapes (cold path).
2. **64-byte-aligned `BackendState` + read-before-write in `record_success()`:** check `load() != 0` before calling `store(0)`. Pre-compute `Backend::host_header: HeaderValue` once at startup.
3. **Unified `Selection` with optional tracking:** single `Arc<Backend>` plus `tracked: bool`. `RoundRobin` and `SmoothWeightedRoundRobin` return `Selection::untracked`; `LeastConnections` returns `Selection::tracked` (RAII `Drop`).
4. **Zero-allocation hot-path fast routes:**
   - `Router::has_host_routes()` skips cloning `Host` when unnecessary (and when needed, clones a ref-counted `HeaderValue`, never a `String`).
   - `build_upstream_uri` clones `PathAndQuery` directly without re-parsing when `!strip_prefix || prefix == "/"`.
   - `strip_hop_by_hop` uses pre-validated `static HeaderName`s and fast-skips `keep-alive`/`close` to avoid allocating `Vec`.
   - `ProxyContext` bundles `state`, `client`, and `metrics` behind a single `Arc`.

## Consequences

- **Positive:** less cache-line contention, less atomic traffic, and lower allocator pressure while keeping the code readable and idiomatic (zero `unsafe`).
- **Negative:** `Metrics` uses slightly more memory (~1 KB instead of ~72 bytes) and scraping `/metrics` sums 16 shards (negligible on the cold path).

## Measured Impact (Before vs After)

Measured in the same environment (16 cores, `proxy=0-3`, `loadgen=4-7`, `upstream=8-11`, `10s` + `2s` warmup, `0` errors; source: [`baseline-v0.2.0.md`](../../benches/results/baseline-v0.2.0.md) vs [`latest.md`](../../benches/results/latest.md)):

| Scenario | `dprx-mt` Before | `dprx-mt` After | req/s Delta | `p99` Before → After |
| :--- | ---: | ---: | ---: | ---: |
| `small-c64` | 210,927 | **219,579** | **+4.1%** | 0.478 → **0.461 ms** |
| `small-c256` | 220,267 | **229,319** | **+4.1%** | 1.849 → **1.776 ms** |
| `64k-c128` | 62,686 | **63,344** | **+1.0%** | 3.385 → 3.398 ms |
| `close-c128` | 95,800 | **99,384** | **+3.7%** | 1.303 → **1.293 ms** |
| **`lb-swrr-c256`** | 181,590 | **223,686** | **+23.2%** | 2.230 → **1.824 ms (-18.2%)** |

The largest gain (`+23.2%` on `lb-swrr-c256`) came from removing unnecessary atomic writes on `active_conns` (`Selection::untracked` for SWRR/RR) and `Backend::record_success()` (read-before-write), which previously caused heavy cache-line invalidation across the 4 worker cores when balancing across 3 upstreams.
