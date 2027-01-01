# 02. Rust Concepts Used in `dprx`

If you come from another language (or are still learning Rust), this guide maps each pattern used in `dprx` to the performance or safety problem it solves.

## 1. `#![forbid(unsafe_code)]` — Compiler-Enforced Memory Safety

Both `src/lib.rs` and `src/main.rs` declare `#![forbid(unsafe_code)]` at crate root. That turns any `unsafe` block anywhere in `dprx` into a hard compile error: HTTP parsing, TLS termination, SNI routing, ACME JWS signing, streaming compression, rate limiting, and lock-free hot reloads are all implemented in 100% safe Rust.

## 2. `async/await` and Lightweight Tasks (Tokio)

Instead of spawning one OS thread per connection, `tokio::spawn` creates a lightweight task (a few hundred bytes). Whenever a connection waits on network I/O (`read`/`write`), the task yields the thread back to the runtime so it can serve thousands of other connections.

- See: [`src/server/mod.rs`](../../src/server/mod.rs) and [`src/proxy/upgrade.rs`](../../src/proxy/upgrade.rs).

## 3. `Arc<T>` and the `Send + Sync` Traits

`Arc` (*Atomic Reference Counted*) allows sharing immutable data across threads safely without copying. The compiler only permits values to cross threads when they implement `Send` (safe to move to another thread) and `Sync` (safe to share by reference `&T`).

- See: `Arc<Metrics>`, `Arc<UpstreamMetrics>`, `Arc<Backend>`, `Arc<dyn LoadBalancer>`, `Arc<ProxyContext>`, `Arc<SniCertResolver>`.

## 4. RAII and the `Drop` Trait

In Rust you don't need to remember `finally { release(); }`. When a value goes out of scope (via normal return, `?` error propagation, or cancellation of an async future), Rust automatically runs `Drop::drop`.

`dprx` relies on RAII in four key places:
1. **`Selection` (`src/balancer/mod.rs`):** when `tracked == true` (`LeastConnections`), it increments `active_conns` on acquisition and always decrements it when the response stream (even when wrapped inside `CompressedBody`) or WebSocket tunnel finishes.
2. **`ActiveConnectionGuard` (`src/metrics/mod.rs`):** keeps the `dprx_active_connections` gauge accurate.
3. **`OwnedSemaphorePermit` (`src/server/mod.rs`):** acquired with non-blocking `Semaphore::try_acquire_owned()` for `max_connections` and moved into the connection task so the slot is released automatically on disconnect.
4. **`impl Drop for AppState` (`src/config/reload.rs`):** once a `SIGHUP` reload swaps in a new configuration and the last in-flight request using the old snapshot finishes, dropping the old `AppState` automatically signals its background health checkers and ACME renewal task to exit.

## 5. `ArcSwap` vs `RwLock` (Lock-Free Snapshots)

An `RwLock` forces every reader to modify a shared reader counter; on 4–16 cores at hundreds of thousands of req/s, that cache line bounces constantly between CPUs (*cache-line bouncing*). `ArcSwap` lets readers grab the active snapshot with near-zero overhead while writers publish a new snapshot atomically via `.store(...)`.

`dprx` uses `ArcSwap` in three places:
- **`AppState` (`src/config/reload.rs`):** atomic `SIGHUP` hot reloads of routes, upstreams, rate limits, compression, and TLS config (see [ADR 0003](../adr/0003-lock-free-hot-reload-with-arc-swap.md)).
- **`ReloadableClient` (`src/proxy/client.rs`):** lock-free pool rebuild when `[pool]` changes (`pool_generation` check).
- **`SniCertResolver` (`src/server/tls.rs`):** implements `rustls::server::ResolvesServerCert` over `ArcSwap<CertTable>` so TLS handshakes resolve exact/wildcard/default certs without locks while `SIGHUP` or background ACME renewals publish new certificates live.

## 6. Custom `Body` Wrappers, `Pin`, and Selective Dynamic Dispatch (`ProxyBody`)

Hyper 1.x models HTTP payloads via the `hyper::body::Body` trait (`poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>)`). `dprx` composes zero-copy streaming wrappers without buffering full bodies in RAM:
- **`LimitedIncoming` (`src/proxy/client.rs`):** counts streamed request bytes on the fly and aborts with `BodyLimitError::LimitExceeded` (`413`) as soon as `max_body_size` is crossed.
- **`TrackedIncoming` (`src/proxy/mod.rs`):** pairs `hyper::body::Incoming` with `Selection` so RAII outlives the entire response stream.
- **`ProxyBody` (`src/proxy/mod.rs`):** a 3-variant enum (`Stream(TrackedIncoming)`, `Full(Full<Bytes>)`, `Compressed(CompressedBody)`). Uncompressed responses take `ProxyBody::Stream` with **static dispatch and zero heap allocation**; only when dynamic compression is active does `CompressedBody` (`src/proxy/compress.rs`) box the encoder stream (`Pin<Box<dyn Stream + Send>>`) to keep `ProxyBody` compact on the stack.

## 7. `Ordering::Relaxed` Atomics, Sharding, and Read-Before-Write

For metrics counters and `RoundRobin` cursors we do not need to synchronize surrounding memory across threads. `Ordering::Relaxed` guarantees atomicity without emitting expensive memory barriers between cores.

In addition, `dprx` applies three multi-core cache optimizations (see [ADR 0007](../adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md) and [ADR 0009](../adr/0009-sni-acme-rate-limiting-compression-and-upstream-metrics.md)):
- **Cache-line alignment (`#[repr(align(64))]`) and sharding (`Metrics` & `UpstreamMetrics`):** each thread increments its own shard in L1 cache without invalidating other cores' caches. Embedding `Arc<UpstreamMetrics>` directly on `CompiledRoute` eliminates any `HashMap` lookup on the hot path.
- **Read-before-write (`Backend::record_success`):** checking `load() != 0` before calling `store(0)` avoids unnecessary MESI invalidation traffic on healthy requests.
- **64-shard `Mutex<HashMap>` (`IpRateLimiter`):** partitioning per-IP GCRA state across 64 independent shards avoids a global lock while enforcing deterministic per-shard memory bounds (`max_tracked_ips`).

## 8. Error Handling Without `.unwrap()` in Production

- `thiserror` (`ConfigError`, `BodyLimitError`) defines typed library errors.
- `anyhow::Result` attaches human-readable context (`.with_context(...)`) during startup, reloads, TLS PEM loading, and ACME orders.
- The network hot path never calls `.unwrap()` or `.expect()`: upstream failures map cleanly to `413`, `429`, `502`, `503`, or `504`.
