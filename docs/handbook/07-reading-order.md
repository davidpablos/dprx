# 07. Recommended Reading Order (Studying `dprx`)

If you are learning Rust and network programming, **do not start with `src/server/runtime.rs`**. Follow this progressive order from simplest to most advanced; each step introduces 1–2 concrete concepts already documented in the source (`//!` and `///`).

---

## Stage 1 — Foundations (Types, Errors, and Configuration)

1. **[`src/lib.rs`](../../src/lib.rs)** *(1 min)* — High-level crate map and why `lib.rs` exists alongside `main.rs`.
2. **[`src/proxy/errors.rs`](../../src/proxy/errors.rs)** *(2 min)* — Building static HTTP responses without heap allocation.
3. **[`src/config/mod.rs`](../../src/config/mod.rs)** *(10 min)* — `serde`, TOML defaults, typed errors with `thiserror`, and semantic validation before binding sockets.
   - *Look at:* `Config::validate()` and `normalize_prefix()`.

## Stage 2 — Lock-Free Structures and Concurrency

4. **[`src/metrics/mod.rs`](../../src/metrics/mod.rs)** *(10 min)* — **Cache-line-aligned sharding (`#[repr(align(64))]`)** + `thread_local!` + RAII `ActiveConnectionGuard`.
   - *Question to ponder:* Why is `Ordering::Relaxed` safe here instead of `Ordering::SeqCst`?
5. **[`src/balancer/mod.rs`](../../src/balancer/mod.rs)** *(15 min)* — `BackendState` isolated from immutable metadata, **read-before-write** in `record_success()`, `LoadBalancer: Send + Sync`, and `Selection::tracked` vs `Selection::untracked`.
   - *Look at:* `impl Drop for Selection`.
6. **[`src/balancer/round_robin.rs`](../../src/balancer/round_robin.rs)** *(5 min)* — The simplest balancer: `AtomicUsize::fetch_add` + `wrapping_add`.
7. **[`src/balancer/least_conn.rs`](../../src/balancer/least_conn.rs)** *(5 min)* — Minimum selection + rotating `tie_breaker` cursor to prevent herding onto index `0`.
8. **[`src/balancer/smooth_wrr.rs`](../../src/balancer/smooth_wrr.rs)** *(10 min)* — Precomputed exact Nginx SWRR cycle for a lock-free fast path + dynamic `Mutex` fallback.

## Stage 3 — Routing and HTTP Protocol

9. **[`src/router/mod.rs`](../../src/router/mod.rs)** *(10 min)* — `matchit` radix tree, `/{*rest}` catch-all syntax, segment boundaries, and zero-alloc `strip_port` (including IPv6).
10. **[`src/proxy/headers.rs`](../../src/proxy/headers.rs)** *(10 min)* — RFC 9110 §7.6.1 (hop-by-hop), static `HeaderName`s, fast-skip avoiding `Vec` in `Connection`, and RFC 7239 `Forwarded`.
11. **[`src/proxy/client.rs`](../../src/proxy/client.rs)** *(5 min)* — Keep-alive pool configuration in Hyper 1.x (and the mandatory `TokioTimer` pitfall).
12. **[`src/proxy/upgrade.rs`](../../src/proxy/upgrade.rs)** *(5 min)* — `Connection: Upgrade` detection and bidirectional TCP tunneling with `tokio::io::copy_bidirectional`.
13. **[`src/proxy/mod.rs`](../../src/proxy/mod.rs)** *(15 min)* — **The heart of the proxy.** `ProxyContext`, `ProxyBody = Either<TrackedIncoming, Full<Bytes>>`, `TrackedIncoming` (`impl Body`), and `handle_request()` end-to-end.

## Stage 4 — Runtime, Signals, and Lifecycle

14. **[`src/config/reload.rs`](../../src/config/reload.rs)** *(10 min)* — Immutable snapshots with `ArcSwap`, automatic health-checker shutdown on `Drop`, and `SIGHUP`.
15. **[`src/balancer/health.rs`](../../src/balancer/health.rs)** *(8 min)* — Background task using `tokio::select!` and `watch::Receiver<bool>`.
16. **[`src/server/shutdown.rs`](../../src/server/shutdown.rs)** *(8 min)* — `ConnectionTracker` (why we don't use `hyper-util`'s `GracefulShutdown` directly with `UpgradeableConnection`) and `SIGINT`/`SIGTERM`.
17. **[`src/server/mod.rs`](../../src/server/mod.rs)** *(10 min)* — `socket2` (`SO_REUSEADDR`, `SO_REUSEPORT`, `backlog`, `TCP_NODELAY`) and `accept()` loop with `http1::Builder::serve_connection(...).with_upgrades()`.
18. **[`src/server/runtime.rs`](../../src/server/runtime.rs)** *(10 min)* — Side-by-side comparison of `run_multi_thread` and `run_thread_per_core`.
19. **[`src/main.rs`](../../src/main.rs)** *(3 min)* — `mimalloc` allocator, `clap` CLI, and `tracing_subscriber`.

## Stage 5 — Verification and Performance

20. **[`tests/integration.rs`](../../tests/integration.rs)** — Reliable patterns for testing async networked systems in Tokio.
21. **[`benches/upstream/src/main.rs`](../../benches/upstream/src/main.rs)** and **[`benches/loadgen/src/main.rs`](../../benches/loadgen/src/main.rs)** — Synthetic benchmark design with a log-linear microsecond histogram that avoids sorting millions of samples.

---

### Study Tip

Run:
```bash
cargo doc --no-deps --open
```
to browse the module tree in your browser with cross-linked types, traits, and explanations.
