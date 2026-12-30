# ADR 0008: TLS Termination, HTTP/2 ALPN, and Production Hardening

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

`dprx` v0.2.x delivered a fast, RFC-compliant HTTP/1.1 reverse proxy with lock-free hot reload, load balancing, health checks, and benchmark parity with Nginx. However, deploying `dprx` in front of real internet-facing services requires capabilities that go beyond raw plain-HTTP forwarding:

1. **TLS termination and HTTP/2:** Browsers and modern API clients connect over HTTPS with ALPN (`h2` + `http/1.1`), and certificates must rotate on `SIGHUP` (e.g. Let's Encrypt / certbot renewals) without dropping active connections.
2. **Resource and abuse limits:** Without a connection cap (`max_connections`) and request body cap (`max_body_size`), a single misbehaving client can exhaust file descriptors or stream unbounded payloads.
3. **Resilience during backend restarts:** Even with passive health checks, the first request to hit a freshly crashed backend fails with `502 Bad Gateway` unless safe idempotent requests are retried onto a healthy peer.
4. **Operational parity on `SIGHUP`:** Changing `[pool]` timeouts or buffer sizes previously required a process restart.
5. **Observability and latency visibility:** Production alerting needs request latency histograms (`p50`/`p95`/`p99`) and `X-Request-Id` correlation without adding timer overhead when `/metrics` is disabled.
6. **Runtime efficiency:** Pinning `thread-per-core` workers to dedicated CPU cores (`core_affinity`) prevents kernel scheduler migration between L1/L2 caches, and enabling vectored writes (`writev`) plus configurable HTTP/1.1 read buffers improves large-payload throughput.

## Decision

1. **Optional TLS termination + HTTP/2 (`src/server/tls.rs`, `src/server/mod.rs`):**
   - Add an optional `[tls]` section in `dprx.toml` powered by `tokio-rustls` + `aws-lc-rs` (TLS 1.3 with post-quantum `X25519MLKEM768` support + TLS 1.2) and `rustls-pemfile`.
   - Omitting `[tls]` runs pure plain-TCP HTTP/1.1 listeners with zero TLS overhead, keeping plain HTTP benchmarks completely unaffected.
   - Use `hyper_util::server::conn::auto::Builder` on TLS listeners so clients automatically negotiate `h2` or `http/1.1` via ALPN while upstreams continue using pooled HTTP/1.1 (synthesizing `Host` from HTTP/2 `:authority` when `preserve_host = true` and normalizing the forwarded request version to `HTTP/1.1`).
   - Store `Option<TlsAcceptor>` inside the immutable `AppState` snapshot swapped via `ArcSwap` so `SIGHUP` atomically rotates PEM certificates for all new handshakes without interrupting active TLS connections.
2. **Admission control and streaming body limits:**
   - Enforce optional `server.max_connections` with an owned `tokio::sync::Semaphore` permit acquired via non-blocking `try_acquire_owned()` on `accept()`, immediately dropping excess sockets and incrementing `dprx_rejected_connections_total`.
   - Enforce optional `server.max_body_size` via a fast-path check on `Content-Length` / `Body::size_hint()` plus a zero-allocation streaming wrapper (`LimitedIncoming`) that aborts oversized chunked bodies mid-stream and returns `413 Payload Too Large`.
3. **Cross-backend idempotent failover retries (`pool.max_retries`):**
   - Retry failed upstream attempts (connection/request errors or timeouts) onto a different healthy backend only when `method` is idempotent (`GET`, `HEAD`, `OPTIONS`, `PUT`, `DELETE`), the request has an empty body (`is_end_stream()`), and the upstream has more than one backend.
4. **Hot-reloadable `[pool]` via `ReloadableClient` (`src/proxy/client.rs`):**
   - Track a monotonic `pool_generation: u64` inside `AppState` (incremented only when `PoolConfig` actually changes on `SIGHUP`). `ReloadableClient` wraps `ArcSwap<VersionedClient>` and rebuilds the Hyper client pool lazily on generation mismatch (fast path: one lock-free `ArcSwap::load()` + integer comparison).
5. **Opt-in `X-Request-Id` and sharded Prometheus latency histograms:**
   - `server.request_id = true` preserves an incoming `X-Request-Id` or generates a fast 128-bit hex ID, forwarding it upstream and echoing it on the client response.
   - `Metrics` includes a 16-shard cache-line-aligned Prometheus histogram (`dprx_request_duration_seconds_*`) gated by `latency_enabled` (enabled automatically when `metrics_listen` is configured, disabled otherwise so non-metrics runs pay zero `Instant::now()` overhead).
6. **CPU core pinning, `writev`, and `#![forbid(unsafe_code)]`:**
   - Pin each `thread-per-core` worker thread to a dedicated core from the process's allowed affinity mask (`core_affinity::get_core_ids()`, respecting `taskset` / cgroup cpusets).
   - Enable `writev(true)` on HTTP/1.1 servers/clients, `retry_canceled_requests(true)` for stale keep-alive sockets, and configurable `pool.read_buffer_bytes` (default `65536`).
   - Enforce `#![forbid(unsafe_code)]` at crate root (`src/lib.rs` and `src/main.rs`).

## Alternatives Considered

- **OpenSSL (`tokio-openssl`):** Rejected due to C FFI memory-safety surface, system library version coupling, and slower build portability compared to `rustls`.
- **`ring` instead of `aws-lc-rs`:** `rustls` 0.23.49 deprecated `ring::default_provider()` due to lack of post-quantum key exchange; `aws-lc-rs` is rustls's official default provider with full TLS 1.3 post-quantum support and optimized hardware crypto.
- **Per-request `Instant::now()` unconditionally:** Rejected to keep the zero-metrics benchmark hot path free of extra clock reads.
- **Buffering POST bodies to retry non-empty requests:** Rejected because it would break `O(1)` streaming memory guarantees (ADR 0002).

## Consequences

### Positive
- Full HTTPS + HTTP/2 termination with zero-downtime certificate rotation on `SIGHUP`.
- Strong production guardrails (`max_connections`, `max_body_size`, idempotent failover retries, `X-Request-Id`, latency histograms) with `#![forbid(unsafe_code)]`.
- Plain HTTP hot path stays untouched when `[tls]`, `max_connections`, `max_body_size`, `request_id`, and `metrics_listen` are not enabled.

### Trade-offs
- Adding `tokio-rustls` + `aws-lc-rs` increases cold compile time slightly and adds ~1.5 MB to the release binary.
- TLS handshakes and HTTP/2 framing add CPU work compared to plain HTTP/1.1, which is why `[tls]` is strictly opt-in in `dprx.toml`.
- Retrying requests with non-empty bodies (e.g. `POST` or `PUT` with payload) is intentionally not performed to preserve constant-memory streaming.
