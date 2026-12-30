# 02. Rust Concepts Used in `dprx`

If you come from another language (or are still learning Rust), this guide maps each pattern used in `dprx` to the performance or safety problem it solves.

## 1. `async/await` and Lightweight Tasks (Tokio)

Instead of spawning one OS thread per connection, `tokio::spawn` creates a lightweight task (a few hundred bytes). Whenever a connection waits on network I/O (`read`/`write`), the task yields the thread back to the runtime so it can serve thousands of other connections.

- See: [`src/server/mod.rs`](../../src/server/mod.rs) and [`src/proxy/upgrade.rs`](../../src/proxy/upgrade.rs).

## 2. `Arc<T>` and the `Send + Sync` Traits

`Arc` (*Atomic Reference Counted*) allows sharing immutable data across threads safely without copying. The compiler only permits values to cross threads when they implement `Send` (safe to move to another thread) and `Sync` (safe to share by reference `&T`).

- See: `Arc<Metrics>`, `Arc<Backend>`, `Arc<dyn LoadBalancer>`, `Arc<ProxyContext>`.

## 3. RAII and the `Drop` Trait

In Rust you don't need to remember `finally { decrement(); }`. When a value goes out of scope (via normal return, `?` error propagation, or cancellation of an async future), Rust automatically runs `Drop::drop`.

`dprx` uses this in three key places:
1. **`Selection` (`src/balancer/mod.rs`):** when `tracked == true` (`LeastConnections`), it increments `active_conns` on acquisition and always decrements it when the response stream or WebSocket tunnel finishes.
2. **`ActiveConnectionGuard` (`src/metrics/mod.rs`):** keeps the `dprx_active_connections` gauge accurate.
3. **`impl Drop for AppState` (`src/config/reload.rs`):** once a `SIGHUP` reload swaps in a new configuration and the last in-flight request using the old snapshot finishes, dropping the old `AppState` automatically signals its background health checkers to exit.

## 4. `ArcSwap` vs `RwLock`

An `RwLock` forces every reader to modify a shared reader counter; on 4–16 cores at hundreds of thousands of req/s, that cache line bounces constantly between CPUs (*cache-line bouncing*). `ArcSwap<AppState>` lets readers grab the active snapshot with near-zero overhead while writers publish a new snapshot atomically via `.store(...)`.

- See: [`src/config/reload.rs`](../../src/config/reload.rs) and [ADR 0003](../adr/0003-lock-free-hot-reload-with-arc-swap.md).

## 5. Zero-Allocation Enums (`Either` instead of `BoxBody`)

`Box<dyn Body>` allocates on the heap and dispatches through a vtable for every response chunk. Using `http_body_util::Either<TrackedIncoming, Full<Bytes>>` resolves the type at compile time (static dispatch) and avoids unnecessary heap allocations.

- See: [`src/proxy/mod.rs`](../../src/proxy/mod.rs).

## 6. `Ordering::Relaxed` Atomics, Sharding, and Read-Before-Write

For metrics counters and `RoundRobin` cursors we do not need to synchronize surrounding memory across threads. `Ordering::Relaxed` guarantees atomicity without emitting expensive memory barriers between cores.

In addition, `dprx` applies two modern CPU cache optimizations (see [ADR 0007](../adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md)):
- **Cache-line alignment (`#[repr(align(64))]`) and sharding (`Metrics`):** each thread increments its own shard in L1 cache without invalidating other cores' caches.
- **Read-before-write (`Backend::record_success`):** checking `load() != 0` before calling `store(0)` avoids unnecessary MESI invalidation traffic on healthy requests.

## 7. Error Handling Without `.unwrap()` in Production

- `thiserror` (`ConfigError`) defines typed library errors.
- `anyhow::Result` attaches human-readable context (`.with_context(...)`) during startup and reload.
- The network hot path never calls `.unwrap()` or `.expect()`: upstream failures map cleanly to `502`, `503`, or `504`.
