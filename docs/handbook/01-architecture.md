# 01. Architecture of `dprx`

This chapter explains how `dprx` is structured internally and what happens to each HTTP request from the moment it hits the TCP socket until the last byte is returned to the client.

## Request Lifecycle

```mermaid
flowchart LR
    C["HTTP/1.1 & HTTP/2 Client"] --> L["TcpListener (socket2: SO_REUSEPORT, backlog 4096, TCP_NODELAY, Semaphore)"]
    L --> S["serve_listener (HTTP/1.1 + ACME HTTP-01) / serve_tls_listener (SNI + ALPN h2/h1)"]
    S --> H["proxy::handle_request + GCRA Rate Limit (429) + LimitedIncoming (413)"]
    H --> M["Metrics (Sharded Global + Per-Upstream + Latency Histogram)"]
    H --> SNAP["ArcSwap<AppState>.load() (lock-free)"]
    SNAP --> R["Router (Host/:authority + matchit radix tree)"]
    R --> LB["LoadBalancer (RR / Smooth WRR / Least-Conn + Retries)"]
    LB --> HDR["Headers RFC 9110 + RFC 7239 + X-Request-Id"]
    HDR --> CL["ReloadableClient (Hyper 1.x Keep-Alive Pool) + Compression (zstd/br/gzip)"]
    CL --> U["Upstream Backend"]
```

1. **Accepting the connection (`src/server/mod.rs`):** `socket2` creates the listener with IPv4/IPv6 support, `SO_REUSEADDR`, `SO_REUSEPORT`, and a high backlog (`4096` by default). If `max_connections` is configured, a non-blocking `Semaphore::try_acquire_owned()` admission check drops excess connections immediately. After each `accept()`, `TCP_NODELAY` is enabled.
2. **TLS SNI, ACME & reading headers (`src/server/tls.rs`, `src/server/acme.rs`, `src/server/mod.rs`):**
   - Plain HTTP listeners use `hyper::server::conn::http1::Builder` with `keep_alive(true)`, `pipeline_flush(true)`, `writev(true)`, and `header_read_timeout`.
   - Optional TLS listeners (`[tls]`) load the current `TlsAcceptor` from `ArcSwap<AppState>`, resolve exact/wildcard/default certificates lock-free via `SniCertResolver` (`ArcSwap<CertTable>`), perform the TLS handshake within `header_read_timeout`, and serve HTTP/2 or HTTP/1.1 via `hyper_util::server::conn::auto::Builder` based on ALPN.
   - When `[tls.acme]` is configured, HTTP listeners serve `/.well-known/acme-challenge/<token>` directly from `AcmeChallengeStore` before redirects or routing, while a background manager auto-issues/renews certificates and injects them live into `SniCertResolver`.
3. **Lock-free state lookup, redirects & rate limiting (`src/config/reload.rs`, `src/proxy/rate_limit.rs`):** `ctx.state.load()` obtains an atomic, lock-free `Arc<AppState>` snapshot. Optional `redirect_http_to_https` responds with `308 Permanent Redirect` on plain HTTP. Optional global and per-route GCRA per-IP rate limiters enforce smooth burst caps with `429 Too Many Requests` + `Retry-After`.
4. **Body size guard & routing (`src/proxy/mod.rs`, `src/router/mod.rs`):** if `max_body_size` is set, oversized `Content-Length` / `size_hint()` requests are rejected immediately with `413 Payload Too Large`, and streaming bodies are wrapped in zero-alloc `LimitedIncoming`. Routing inspects `Host` (or HTTP/2 `:authority`) only when needed and queries the virtual-host `matchit` radix tree. Each `CompiledRoute` embeds an `Arc<UpstreamMetrics>` for zero-lookup per-upstream Prometheus counters.
5. **Backend selection & failover retries (`src/balancer/`, `src/proxy/mod.rs`):** `RoundRobin` and `SmoothWeightedRoundRobin` return `Selection::untracked`; `LeastConnections` returns `Selection::tracked` (RAII `Drop`). For idempotent empty-body requests on multi-backend pools, failed upstream attempts are retried onto a different healthy backend up to `pool.max_retries`.
6. **URI and header preparation (`src/proxy/headers.rs`):**
   - When `strip_prefix` is `false`, `PathAndQuery` is cloned directly without re-parsing the URI.
   - HTTP/2 client requests have their version normalized to `HTTP/1.1` for the upstream pool (synthesizing `Host` from `:authority` when `preserve_host = true`).
   - For HTTP upgrades (`Connection: Upgrade` + `Upgrade`), `hyper::upgrade::on(&mut req)` is captured and upgrade headers are preserved.
   - Otherwise, RFC 9110 §7.6.1 hop-by-hop headers are stripped using pre-validated `static HeaderName`s, avoiding a `Vec` allocation for common tokens (`keep-alive`/`close`).
   - Optionally manages `X-Request-Id` and appends `Forwarded` (RFC 7239), `X-Forwarded-For`, `X-Forwarded-Proto` (`http`/`https`), `X-Forwarded-Host`, and `Via: 1.1 dprx`.
7. **Streaming forwarding (`src/proxy/client.rs`):** `ctx.client.get(pool_gen, &pool_cfg)` returns the hot-reloadable Hyper 1.x keep-alive pool (`writev(true)`, `retry_canceled_requests(true)`, configurable `read_buffer_bytes`) and streams `LimitedIncoming` to the upstream within `request_timeout_ms`. `Backend::record_success()` uses read-before-write to avoid dirtying the cache line on healthy requests. Errors map to `502`, timeouts to `504`, body-limit breaches to `413`, and empty healthy pools to `503`.
8. **Response, dynamic compression, latency metrics, and RAII cleanup (`src/proxy/compress.rs`):**
   - If the upstream returns `101 Switching Protocols`, `tokio::io::copy_bidirectional` bridges client and upstream.
   - When `[compression]` is enabled and the response is eligible (MIME type, `>= min_size_bytes`, not already encoded), `TrackedIncoming` is streamed through `zstd`, `br`, or `gzip` (`ProxyBody::Compressed`) with `Vary: Accept-Encoding` and weakened `ETag`.
   - Otherwise, the body is returned as `ProxyBody::Stream(TrackedIncoming)` (zero heap `Box`). When `metrics_listen` is enabled, the sharded latency histogram records request duration. When the stream completes or the client disconnects, `Drop` runs on `Selection`.

## Execution Models (`src/server/runtime.rs`)

| Feature | `multi-thread` (default) | `thread-per-core` |
| :--- | :--- | :--- |
| Tokio runtime | One work-stealing pool of `N` threads | `N` independent `current_thread` runtimes |
| CPU affinity | OS scheduler managed | Automatic core pinning via `core_affinity` (respects `taskset`/cpuset) |
| Listeners | Shared HTTP + HTTPS listeners with `SO_REUSEPORT` | 1 `SO_REUSEPORT` HTTP + HTTPS socket per thread |
| Upstream pool | Shared `ReloadableClient` across all `N` threads | **Thread-local** `ReloadableClient` (zero cross-core contention) |
| Best for | Mixed workloads or few long-lived connections | Peak RPS and ultra-low tail latency (`p99`) on multi-core hosts |

## Module Map

```text
src/
├── lib.rs                 # Exports modules for integration tests
├── main.rs                # mimalloc allocator, clap CLI, tracing setup
├── config/
│   ├── mod.rs             # TOML schema and semantic validation
│   └── reload.rs          # Immutable AppState, ArcSwap, and SIGHUP
├── metrics/mod.rs         # Cache-line-sharded counters, latency histogram, /metrics, /healthz
├── balancer/
│   ├── mod.rs             # Backend, Selection (RAII), LoadBalancer trait
│   ├── round_robin.rs     # Lock-free Round Robin
│   ├── smooth_wrr.rs      # Nginx Smooth WRR (precomputed lock-free schedule)
│   ├── least_conn.rs      # Least Connections with rotating tie-breaker
│   └── health.rs          # Periodic background active health checker
├── router/mod.rs          # Virtual hosts + matchit radix tree
├── proxy/
│   ├── mod.rs             # Streaming pipeline, retries, ProxyBody, TrackedIncoming
│   ├── client.rs          # ReloadableClient + LimitedIncoming + Hyper 1.x pool
│   ├── compress.rs        # Dynamic streaming compression (zstd / br / gzip)
│   ├── rate_limit.rs      # Sharded bounded-memory GCRA per-IP rate limiter
│   ├── headers.rs         # RFC 9110 hop-by-hop, RFC 7239 Forwarded, X-Request-Id
│   ├── upgrade.rs         # WebSockets / HTTP 101 copy_bidirectional
│   └── errors.rs          # Static 404 / 413 / 429 / 502 / 503 / 504 / 308 / ACME responses
└── server/
    ├── mod.rs             # socket2 listener, Semaphore gate, HTTP/1.1 & TLS+H2 accept loops
    ├── tls.rs             # tokio-rustls + aws-lc-rs SNI multi-cert resolver & ALPN config
    ├── acme.rs            # Pure-Rust RFC 8555 ACME (Let's Encrypt) HTTP-01 manager
    ├── runtime.rs         # multi-thread vs thread-per-core (+ core_affinity)
    └── shutdown.rs        # ConnectionTracker + SIGTERM/SIGINT signals
```
