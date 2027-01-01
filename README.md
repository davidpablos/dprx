# dprx

High-performance HTTP/1.1 & HTTP/2 TLS reverse proxy written in Rust (`#![forbid(unsafe_code)]`) on top of **Tokio**, **Hyper 1.x**, and **`tokio-rustls`**, rebuilt from scratch after retiring the original `mio` + `fork()` prototype.

## Key Features

- **TLS termination, SNI multi-cert, HTTP/2, & automatic ACME (opt-in `[tls]`):** powered by `tokio-rustls` + `aws-lc-rs` (TLS 1.3 with post-quantum key exchange + TLS 1.2), automatic ALPN negotiation (`h2` and `http/1.1`), lock-free SNI certificate resolution (exact domains, single-label wildcards `*.example.com`, and fallback), pure-Rust **RFC 8555 ACME (Let's Encrypt) HTTP-01** auto-issuance & renewal with disk caching, optional `308` HTTP→HTTPS redirect, and zero-downtime `SIGHUP` certificate rotation. Omitting `[tls]` runs pure HTTP/1.1 with zero TLS overhead.
- **Zero-copy streaming pipeline & dynamic compression:** forwards requests and responses as streams (`hyper::body::Incoming`) with real backpressure, streaming `max_body_size` enforcement (`413 Payload Too Large`), optional dynamic streaming compression (**`zstd` / `br` / `gzip`** with `Accept-Encoding` negotiation, `Vary: Accept-Encoding`, MIME/size filters, and RFC 9110 ETag weakening), and `O(1)` memory per request (`ProxyBody::Stream` avoids boxing on uncompressed traffic).
- **Per-IP rate limiting (GCRA):** optional global (`[server.rate_limit]`) and per-route (`[routes.rate_limit]`) Generic Cell Rate Algorithm rate limiter partitioned across 64 shards with bounded memory (`max_tracked_ips`), returning `429 Too Many Requests` + `Retry-After`.
- **Dual execution model:**
  - `multi-thread` (Tokio work-stealing runtime with a shared upstream connection pool).
  - `thread-per-core` (one `current_thread` runtime per worker thread, `SO_REUSEPORT`, automatic CPU core pinning via `core_affinity`, and a thread-local upstream pool).
- **HTTP compliance:** end-to-end Keep-Alive, vectored writes (`writev`), hop-by-hop header stripping (RFC 9110 §7.6.1), `Forwarded` (RFC 7239), `X-Forwarded-*`, `Via`, opt-in `X-Request-Id` tracing, and bidirectional tunneling for **WebSockets / `101 Switching Protocols`**.
- **Fast routing:** virtual hosts (`Host` header / HTTP/2 `:authority`) + radix tree (`matchit`) respecting segment boundaries and optional `strip_prefix`.
- **Load balancing and resilience:**
  - Lock-free Round Robin.
  - **Smooth Weighted Round Robin (exact Nginx SWRR)** with a precomputed lock-free periodic schedule.
  - **Least Connections** with an RAII `Drop` guard tied to the response stream lifetime.
  - **Cross-backend idempotent failover retries** (`pool.max_retries`) masking dead backends on `GET`/`HEAD`/`OPTIONS`/`PUT`/`DELETE` requests with empty bodies.
  - **Passive** health checks (temporary eviction and half-open recovery) and periodic background **active** health checks.
- **Production operations:**
  - Admission control via `server.max_connections` (`tokio::sync::Semaphore`) and streaming `server.max_body_size`.
  - Graceful shutdown on `SIGTERM`/`SIGINT` with a configurable drain timeout.
  - Lock-free atomic hot reload on `SIGHUP` (`ArcSwap`) covering routes, upstreams, TLS certificates, and `[pool]` settings (`ReloadableClient`).
  - Optional Prometheus `/metrics` (global counters, **per-upstream labeled counters & healthy backend gauges** preserved across `SIGHUP`, and cache-line-sharded request latency histogram) and `/healthz` endpoint.
  - `mimalloc` global allocator enabled by default (disable with `--no-default-features` to compare against the system allocator).

## Architecture

```mermaid
flowchart LR
    C["HTTP/1.1 & HTTP/2 Clients"] --> L["TCP / TLS Listeners (SO_REUSEPORT, Semaphore, SNI + ACME + ALPN)"]
    L --> T["Tokio (multi-thread / thread-per-core + core pinning)"]
    T --> H["Hyper 1.x Streaming + GCRA Rate Limit (429) + Body Limit (413)"]
    H --> R["Router (Host/:authority + matchit)"]
    R --> B["Balancer (RR / Smooth WRR / Least-Conn RAII + Retries)"]
    B --> P["ReloadableClient (Hyper Keep-Alive Pool) + Compression (zstd/br/gzip)"]
    P --> U["Upstreams"]
    CFG["dprx.toml + TLS Certs + ACME + SIGHUP"] -. "ArcSwap (lock-free)" .-> R
    HC["Active Health Checks"] -. "AtomicBool" .-> B
```

## Quick Start

```bash
# Build in release mode (fat LTO, codegen-units=1, panic=abort)
cargo build --release --workspace

# Validate configuration
./target/release/dprx --validate -c dprx.example.toml

# Run in multi-thread mode (default)
./target/release/dprx -c dprx.example.toml

# Run in thread-per-core mode with 4 workers
./target/release/dprx -c dprx.example.toml --runtime thread-per-core --workers 4

# Hot reload configuration
kill -HUP $(pidof dprx)
```

## Tests and Quality

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Benchmarks vs Nginx

Measured with **`oha 1.17.0`** (default load generator; automatic fallback to `dprx-loadgen`) using **3 Latin-square interleaved rounds** (eliminating thermal throttling and run-order bias) on a 16-core Intel i7-13620H Linux host (`0-3` proxy with 4 workers, `4-7` `oha`, `8-11` synthetic Rust upstreams; `nginx:stable` 1.30.9 Debian/`glibc` with `--network host`, `access_log off`, `proxy_http_version 1.1`, `keepalive 256`, `keepalive_requests 1000000`, `proxy_buffering on` + `64k` buffers; `5s` + `2s` warmup + `1s` cooldown per run; **`0` errors across all 54 runs**):

| Scenario | `dprx-mt` (med) | `dprx-tpc` (med) | `nginx:stable` (med) | Best `dprx` vs Nginx |
| :--- | ---: | ---: | ---: | ---: |
| `small-c64` (128 B KA) | 212,312 (±1.0%) | **236,890** (±2.3%) | **294,663** (±5.2%) | **80.4%** (`tpc`) |
| `small-c256` (128 B KA) | 198,056 (±1.6%) | **216,280** (±0.7%) | **248,518** (±0.4%) | **87.0%** (`tpc`) |
| `64k-c128` (64 KB) | **64,203** (4.01 GB/s) | 55,389 (3.46 GB/s) | **103,078** (6.44 GB/s) | **62.3%** (`mt`) |
| `close-c128` (`Connection: close`) | 86,104 (±1.9%) | **87,054** (±1.3%) | **90,913** (±0.4%) | **95.8%** (`tpc`) |
| `lb-swrr-c256` (3 upstreams SWRR) | 195,940 (±1.6%) | **209,980** (±0.8%) | **232,388** (±3.8%) | **90.4%** (`tpc`) |
| `qps100k-c128` (100k req/s SLA `p99`) | `6.246 ms` | **`1.765 ms`** | `10.050 ms` | **5.7× lower p99** (`tpc`) |

Full table with spreads, `p50`/`p95`/`p99`/`p99.9` latencies, symmetric `VmRSS`, upstream ceiling verification, and **Before vs After** comparison for [ADR 0007](docs/adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md) in [05. Comparative Benchmarking vs Nginx](docs/handbook/05-benchmarking.md).

```bash
# Default: 3 interleaved rounds using `oha` (falls back to `dprx-loadgen`)
./benches/run_bench.sh

# Customize runs, duration, or load generator
RUNS=3 DURATION=10 WARMUP=2 ./benches/run_bench.sh
LOADGEN=dprx-loadgen ./benches/run_bench.sh
```

## Documentation

### Handbook
- [01. Architecture](docs/handbook/01-architecture.md)
- [02. Rust Concepts Used in `dprx`](docs/handbook/02-rust-concepts.md)
- [03. Configuration Reference (`dprx.toml`)](docs/handbook/03-configuration.md)
- [04. Operations, Signals, and Linux Tuning](docs/handbook/04-operations.md)
- [05. Comparative Benchmarking vs Nginx](docs/handbook/05-benchmarking.md)
- [06. Testing Guide (Unit and Integration)](docs/handbook/06-testing-guide.md)
- [07. Recommended Reading Order (Studying `dprx`)](docs/handbook/07-reading-order.md)

### Architecture Decision Records (ADR)
- [ADR Index](docs/adr/README.md)
  - [ADR 0001: Replace `mio` + `nix::fork()` with `tokio` + `hyper` 1.x](docs/adr/0001-tokio-hyper-over-mio-fork.md)
  - [ADR 0002: Streaming HTTP Pipeline with `Either<TrackedIncoming, Full<Bytes>>`](docs/adr/0002-streaming-zero-copy-proxy-pipeline.md)
  - [ADR 0003: Lock-Free Hot Reload with `ArcSwap` and `SIGHUP`](docs/adr/0003-lock-free-hot-reload-with-arc-swap.md)
  - [ADR 0004: Precomputed Lock-Free Smooth WRR and RAII Least Connections](docs/adr/0004-load-balancing-swrr-and-raii-least-conn.md)
  - [ADR 0005: Dual Runtime Mode (`multi-thread` vs `thread-per-core`)](docs/adr/0005-multi-thread-vs-thread-per-core-reuseport.md)
  - [ADR 0006: Fair Nginx Benchmark Methodology](docs/adr/0006-fair-nginx-benchmark-methodology.md)
  - [ADR 0007: Hot-Path Optimizations (Zero-Alloc and Cache-Line Alignment)](docs/adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md)
  - [ADR 0008: TLS Termination, HTTP/2 ALPN, and Production Hardening](docs/adr/0008-tls-http2-and-production-hardening.md)
  - [ADR 0009: SNI Multi-Certificate, ACME HTTP-01, GCRA Rate Limiting, Streaming Compression, and Per-Upstream Metrics](docs/adr/0009-sni-acme-rate-limiting-compression-and-upstream-metrics.md)

## License

MIT — see [LICENSE](LICENSE).
