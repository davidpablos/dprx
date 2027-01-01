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
12. **[`src/proxy/rate_limit.rs`](../../src/proxy/rate_limit.rs)** *(8 min)* — Sharded 64-partition GCRA per-IP rate limiter with bounded memory eviction.
13. **[`src/proxy/compress.rs`](../../src/proxy/compress.rs)** *(10 min)* — RFC 9110 `Accept-Encoding` negotiation (`zstd`/`br`/`gzip`), MIME/size filters, ETag weakening, and streaming `CompressedBody`.
14. **[`src/proxy/upgrade.rs`](../../src/proxy/upgrade.rs)** *(5 min)* — `Connection: Upgrade` detection and bidirectional TCP tunneling with `tokio::io::copy_bidirectional`.
15. **[`src/proxy/mod.rs`](../../src/proxy/mod.rs)** *(15 min)* — **The heart of the proxy.** `ProxyContext`, `ProxyBody` (`Stream`/`Full`/`Compressed`), `TrackedIncoming`, ACME HTTP-01 + redirects, rate limiting, retries, compression, and `handle_request()` end-to-end.

## Stage 4 — Runtime, TLS, ACME, Signals, and Lifecycle

16. **[`src/config/reload.rs`](../../src/config/reload.rs)** *(10 min)* — Immutable snapshots with `ArcSwap` (routes, upstreams with preserved `UpstreamMetrics`, `SniCertResolver`, `AcmeChallengeStore`, `pool_generation`), automatic background task shutdown on `Drop`, and `SIGHUP`.
17. **[`src/balancer/health.rs`](../../src/balancer/health.rs)** *(8 min)* — Background task using `tokio::select!` and `watch::Receiver<bool>`.
18. **[`src/server/tls.rs`](../../src/server/tls.rs)** *(8 min)* — Lock-free `SniCertResolver` (`ResolvesServerCert` + `ArcSwap<CertTable>`) supporting exact domains, wildcards (`*.example.com`), and ALPN (`h2`, `http/1.1`).
19. **[`src/server/acme.rs`](../../src/server/acme.rs)** *(15 min)* — Pure-Rust RFC 8555 ACME v2 client (`ES256` JWS, `rcgen` CSR, `x509-parser` expiry inspection, HTTP-01 challenge store, and live cert installation).
20. **[`src/server/shutdown.rs`](../../src/server/shutdown.rs)** *(8 min)* — `ConnectionTracker` (why we don't use `hyper-util`'s `GracefulShutdown` directly with `UpgradeableConnection`) and `SIGINT`/`SIGTERM`.
21. **[`src/server/mod.rs`](../../src/server/mod.rs)** *(12 min)* — `socket2` (`SO_REUSEADDR`, `SO_REUSEPORT`, `backlog`, `TCP_NODELAY`), `Semaphore` admission control, plain HTTP/1.1 loop, and TLS + HTTP/2 (`auto::Builder`) accept loop.
22. **[`src/server/runtime.rs`](../../src/server/runtime.rs)** *(10 min)* — Side-by-side comparison of `run_multi_thread` and `run_thread_per_core` (with `core_affinity` CPU pinning).
23. **[`src/main.rs`](../../src/main.rs)** *(3 min)* — `#![forbid(unsafe_code)]`, `mimalloc` allocator, `clap` CLI, and `tracing_subscriber`.

## Stage 5 — Verification and Performance

24. **[`tests/integration.rs`](../../tests/integration.rs)** — Reliable patterns for testing async HTTP/1.1, SNI TLS, HTTP/2 ALPN, mock ACME HTTP-01 flows, streaming compression, rate limiting, and hot reloads in Tokio.
25. **[`benches/upstream/src/main.rs`](../../benches/upstream/src/main.rs)** and **[`benches/loadgen/src/main.rs`](../../benches/loadgen/src/main.rs)** — Synthetic benchmark design with a log-linear microsecond histogram that avoids sorting millions of samples.

---

### Study Tip

Run:
```bash
cargo doc --no-deps --open
```
to browse the module tree in your browser with cross-linked types, traits, and explanations.
