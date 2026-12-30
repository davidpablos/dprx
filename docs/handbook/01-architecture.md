# 01. Architecture of `dprx`

This chapter explains how `dprx` is structured internally and what happens to each HTTP request from the moment it hits the TCP socket until the last byte is returned to the client.

## Request Lifecycle

```mermaid
flowchart LR
    C["HTTP/1.1 Client"] --> L["TcpListener (socket2: SO_REUSEPORT, backlog 4096, TCP_NODELAY)"]
    L --> S["serve_listener (Hyper 1.x HTTP/1.1)"]
    S --> H["proxy::handle_request"]
    H --> M["Metrics (Sharded AtomicU64)"]
    H --> SNAP["ArcSwap<AppState>.load() (lock-free)"]
    SNAP --> R["Router (Host + matchit radix tree)"]
    R --> LB["LoadBalancer (RR / Smooth WRR / Least-Conn)"]
    LB --> HDR["Headers RFC 9110 + RFC 7239"]
    HDR --> CL["ProxyClient (Hyper 1.x Keep-Alive Pool)"]
    CL --> U["Upstream Backend"]
```

1. **Accepting the connection (`src/server/mod.rs`):** `socket2` creates the listener with IPv4/IPv6 support, `SO_REUSEADDR`, `SO_REUSEPORT`, and a high backlog (`4096` by default). After each `accept()`, `TCP_NODELAY` is enabled (disables Nagle's algorithm to avoid artificial 40 ms delays on small responses).
2. **Reading headers:** `hyper::server::conn::http1::Builder` parses HTTP/1.1 with `keep_alive(true)`, `pipeline_flush(true)`, and `header_read_timeout` (basic slowloris protection).
3. **Lock-free state lookup (`src/config/reload.rs`):** `ctx.state.load()` obtains an atomic, lock-free `Arc<AppState>` snapshot. `ProxyContext` bundles `state`, `client`, and `metrics` under a single `Arc` to cut refcount traffic.
4. **Routing (`src/router/mod.rs`):** only inspects the `Host` header (cloning a ref-counted `HeaderValue`, never allocating a `String`) when `has_host_routes()` or `add_forwarded_headers` is enabled. Looks up the virtual-host radix tree (`matchit`) first and falls back to the default router.
5. **Backend selection (`src/balancer/`):** `RoundRobin` and `SmoothWeightedRoundRobin` return `Selection::untracked` (zero atomic RMWs on `active_conns`); `LeastConnections` returns `Selection::tracked` (incremented on acquire and decremented via RAII `Drop`).
6. **URI and header preparation (`src/proxy/headers.rs`):**
   - When `strip_prefix` is `false`, `PathAndQuery` is cloned directly without re-parsing the URI.
   - For HTTP upgrades (`Connection: Upgrade` + `Upgrade`), `hyper::upgrade::on(&mut req)` is captured and upgrade headers are preserved.
   - Otherwise, RFC 9110 §7.6.1 hop-by-hop headers are stripped using pre-validated `static HeaderName`s, avoiding a `Vec` allocation for common tokens (`keep-alive`/`close`).
   - Optionally appends `Forwarded` (RFC 7239), `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Host`, and `Via: 1.1 dprx`.
7. **Streaming forwarding:** `ctx.client.request(req)` streams the `hyper::body::Incoming` body to the upstream with a timeout (`request_timeout_ms`). `Backend::record_success()` uses read-before-write to avoid dirtying the cache line on healthy requests. Errors map to `502 Bad Gateway`, timeouts to `504 Gateway Timeout`, and empty healthy pools to `503 Service Unavailable`.
8. **Response and RAII cleanup:**
   - If the upstream returns `101 Switching Protocols`, `tokio::io::copy_bidirectional` bridges client and upstream.
   - For regular HTTP responses, the body is wrapped in `TrackedIncoming` inside `Either::Left` (zero heap `Box`). When the stream completes or the client disconnects, `Drop` runs on `Selection` (decrementing `active_conns` if `tracked == true`).

## Execution Models (`src/server/runtime.rs`)

| Feature | `multi-thread` (default) | `thread-per-core` |
| :--- | :--- | :--- |
| Tokio runtime | One work-stealing pool of `N` threads | `N` independent `current_thread` runtimes |
| Listeners | Shared with `SO_REUSEPORT` | 1 `SO_REUSEPORT` socket per thread |
| Upstream pool | Shared across all `N` threads | **Thread-local** (zero cross-core contention) |
| Best for | Mixed workloads or few long-lived connections | Peak RPS on multi-core hosts under high concurrency |

## Module Map

```text
src/
├── lib.rs                 # Exports modules for integration tests
├── main.rs                # mimalloc allocator, clap CLI, tracing setup
├── config/
│   ├── mod.rs             # TOML schema and semantic validation
│   └── reload.rs          # Immutable AppState, ArcSwap, and SIGHUP
├── metrics/mod.rs         # Cache-line-sharded atomic counters, /metrics, /healthz
├── balancer/
│   ├── mod.rs             # Backend, Selection (RAII), LoadBalancer trait
│   ├── round_robin.rs     # Lock-free Round Robin
│   ├── smooth_wrr.rs      # Nginx Smooth WRR (precomputed lock-free schedule)
│   ├── least_conn.rs      # Least Connections with rotating tie-breaker
│   └── health.rs          # Periodic background active health checker
├── router/mod.rs          # Virtual hosts + matchit radix tree
├── proxy/
│   ├── mod.rs             # Streaming pipeline and TrackedIncoming
│   ├── client.rs          # HTTP/1.1 keep-alive pool (Hyper 1.x)
│   ├── headers.rs         # RFC 9110 hop-by-hop + RFC 7239 Forwarded
│   ├── upgrade.rs         # WebSockets / HTTP 101 copy_bidirectional
│   └── errors.rs          # Static 404 / 502 / 503 / 504 responses
└── server/
    ├── mod.rs             # socket2 listener + HTTP/1.1 accept loop
    ├── runtime.rs         # multi-thread vs thread-per-core
    └── shutdown.rs        # ConnectionTracker + SIGTERM/SIGINT signals
```
