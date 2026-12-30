# dprx

High-performance HTTP/1.1 reverse proxy written in Rust on top of **Tokio** and **Hyper 1.x**, rebuilt from scratch after retiring the original `mio` + `fork()` prototype.

## Key Features

- **Zero-copy streaming pipeline:** forwards requests and responses as streams (`hyper::body::Incoming`) with real backpressure and `O(1)` memory per request (`Either<TrackedIncoming, Full<Bytes>>`, no `BoxBody` allocation on the hot path).
- **Dual execution model:**
  - `multi-thread` (Tokio work-stealing runtime with a shared upstream connection pool).
  - `thread-per-core` (one `current_thread` runtime per worker thread, `SO_REUSEPORT`, and a thread-local upstream pool).
- **HTTP compliance:** end-to-end Keep-Alive, hop-by-hop header stripping (RFC 9110 §7.6.1), `Forwarded` (RFC 7239), `X-Forwarded-*`, `Via`, and bidirectional tunneling for **WebSockets / `101 Switching Protocols`**.
- **Fast routing:** virtual hosts (`Host` header) + radix tree (`matchit`) respecting segment boundaries and optional `strip_prefix`.
- **Load balancing and resilience:**
  - Lock-free Round Robin.
  - **Smooth Weighted Round Robin (exact Nginx SWRR)** with a precomputed lock-free periodic schedule.
  - **Least Connections** with an RAII `Drop` guard tied to the response stream lifetime.
  - **Passive** health checks (temporary eviction and half-open recovery) and periodic background **active** health checks.
- **Production operations:**
  - Graceful shutdown on `SIGTERM`/`SIGINT` with a configurable drain timeout.
  - Lock-free atomic hot reload on `SIGHUP` (`ArcSwap`).
  - Optional Prometheus `/metrics` and `/healthz` endpoint.
  - `mimalloc` global allocator enabled by default (disable with `--no-default-features` to compare against the system allocator).

## Architecture

```mermaid
flowchart LR
    C["HTTP/1.1 Clients"] --> L["TCP Listeners (SO_REUSEPORT, backlog 4096, TCP_NODELAY)"]
    L --> T["Tokio (multi-thread / thread-per-core)"]
    T --> H["Hyper 1.x Streaming"]
    H --> R["Router (Host + matchit)"]
    R --> B["Balancer (RR / Smooth WRR / Least-Conn RAII)"]
    B --> P["Hyper Keep-Alive Pool"]
    P --> U["Upstreams"]
    CFG["dprx.toml + SIGHUP"] -. "ArcSwap (lock-free)" .-> R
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

Measured with **`oha 1.17.0`** (default load generator; automatic fallback to built-in `dprx-loadgen` or `LOADGEN=dprx-loadgen`) on a 16-core Linux host (CPU pinning: `0-3` proxy with 4 workers, `4-7` `oha`, `8-11` synthetic Rust upstreams; `nginx:stable` Debian/`glibc` with `--network host`, `access_log off`, `proxy_http_version 1.1`, `keepalive 256`, `proxy_buffering off`; `10s` duration + `2s` warmup, **`0` errors across all 18 runs**):

| Scenario | `dprx-mt` | `dprx-tpc` | `nginx:stable` | `dprx-mt` vs Nginx | `dprx-tpc` vs Nginx |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `small-c64` (128 B KA) | 217,715 | 221,790 | 300,572 | **72.4%** | **73.8%** |
| `small-c256` (128 B KA) | 227,486 | 197,702 | 250,570 | **90.8%** | **78.9%** |
| `64k-c128` (64 KB stream) | **67,708** (4.23 GB/s) | 57,594 (3.60 GB/s) | 33,172 (2.07 GB/s) | **204.1% (2×)** | **173.6%** |
| `close-c128` (`Connection: close`) | **98,002** | 84,486 | 87,285 | **112.3%** | **96.8%** |
| `lb-swrr-c256` (3 upstreams SWRR) | 225,308 | 204,123 | 240,480 | **93.7%** | **84.9%** |
| `qps100k-c128` (100k req/s SLA `p99`) | **3.743 ms** | **1.534 ms** | 13.366 ms | **3.6× lower p99** | **8.7× lower p99** |

Full table with `p50`/`p95`/`p99`/`p99.9` latencies, RSS, and **Before vs After** comparison for [ADR 0007](docs/adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md) in [05. Comparative Benchmarking vs Nginx](docs/handbook/05-benchmarking.md).

```bash
# Uses `oha` by default when installed, falls back to `dprx-loadgen`
./benches/run_bench.sh

# Explicitly select load generator
LOADGEN=oha ./benches/run_bench.sh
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

## License

MIT — see [LICENSE](LICENSE).
