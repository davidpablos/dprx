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
10. **[`src/proxy/headers.rs`](../../src/proxy/headers.rs)** *(10 min)* — RFC 9110 §7.6.1 (hop-by-hop), static `HeaderName`s, fast-skip avoiding `Vec` in `Connection`, RFC 7239 `Forwarded`, HTTP/2 `:authority` → `Host`, and `X-Request-Id`.
11. **[`src/proxy/client.rs`](../../src/proxy/client.rs)** *(8 min)* — Keep-alive pool configuration in Hyper 1.x (`writev`, `read_buffer_bytes`, mandatory `TokioTimer`), zero-alloc `LimitedIncoming` (`413`), and hot-reloadable `ReloadableClient`.
12. **[`src/proxy/upgrade.rs`](../../src/proxy/upgrade.rs)** *(5 min)* — `Connection: Upgrade` detection and bidirectional TCP tunneling with `tokio::io::copy_bidirectional`.
13. **[`src/proxy/mod.rs`](../../src/proxy/mod.rs)** *(15 min)* — **The heart of the proxy.** `ProxyContext`, `ProxyBody = Either<TrackedIncoming, Full<Bytes>>`, `TrackedIncoming` (`impl Body`), idempotent failover retries, and `handle_request()` end-to-end.

## Stage 4 — Runtime, TLS, Signals, and Lifecycle

14. **[`src/config/reload.rs`](../../src/config/reload.rs)** *(10 min)* — Immutable snapshots with `ArcSwap` (routes, upstreams, `TlsAcceptor`, `pool_generation`), automatic health-checker shutdown on `Drop`, and `SIGHUP`.
15. **[`src/balancer/health.rs`](../../src/balancer/health.rs)** *(8 min)* — Background task using `tokio::select!` and `watch::Receiver<bool>`.
16. **[`src/server/tls.rs`](../../src/server/tls.rs)** *(6 min)* — PEM certificate/key loading with `rustls-pemfile`, `aws-lc-rs`, and ALPN (`h2`, `http/1.1`).
17. **[`src/server/shutdown.rs`](../../src/server/shutdown.rs)** *(8 min)* — `ConnectionTracker` (why we don't use `hyper-util`'s `GracefulShutdown` directly with `UpgradeableConnection`) and `SIGINT`/`SIGTERM`.
18. **[`src/server/mod.rs`](../../src/server/mod.rs)** *(12 min)* — `socket2` (`SO_REUSEADDR`, `SO_REUSEPORT`, `backlog`, `TCP_NODELAY`), `Semaphore` admission control, plain HTTP/1.1 loop, and TLS + HTTP/2 (`auto::Builder`) accept loop.
19. **[`src/server/runtime.rs`](../../src/server/runtime.rs)** *(10 min)* — Side-by-side comparison of `run_multi_thread` and `run_thread_per_core` (with `core_affinity` CPU pinning).
20. **[`src/main.rs`](../../src/main.rs)** *(3 min)* — `#![forbid(unsafe_code)]`, `mimalloc` allocator, `clap` CLI, and `tracing_subscriber`.

## Stage 5 — Verification and Performance

21. **[`tests/integration.rs`](../../tests/integration.rs)** — Reliable patterns for testing async HTTP/1.1, TLS, HTTP/2 ALPN, and hot-reload behavior in Tokio.
22. **[`benches/upstream/src/main.rs`](../../benches/upstream/src/main.rs)** and **[`benches/loadgen/src/main.rs`](../../benches/loadgen/src/main.rs)** — Synthetic benchmark design with a log-linear microsecond histogram that avoids sorting millions of samples.

---

### Study Tip

Run:
```bash
cargo doc --no-deps --open
```
to browse the module tree in your browser with cross-linked types, traits, and explanations.
