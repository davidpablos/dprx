# 05. Comparative Benchmarking vs Nginx

## Goal

Compare **`dprx` (multi-thread)**, **`dprx` (thread-per-core)**, and **Nginx (`nginx:stable`)** reproducibly, fairly, and without configuration bias.

## Load Generator (`oha` Default, `dprx-loadgen` Fallback)

`benches/run_bench.sh` uses **`oha`** as the default load generator for independent validation and open-loop latency correction (`-q` + `--latency-correction` to eliminate *coordinated omission*). If `oha` is not installed (or when `LOADGEN=dprx-loadgen` is set), the script falls back automatically to the built-in zero-dependency Rust generator `benches/loadgen` (`dprx-loadgen`).

```bash
# Default: uses `oha` if installed, otherwise falls back to `dprx-loadgen`
cargo build --release --workspace
./benches/run_bench.sh

# Explicitly select the load generator
LOADGEN=oha ./benches/run_bench.sh
LOADGEN=dprx-loadgen ./benches/run_bench.sh
```

Optional environment variables:
- `LOADGEN=auto` (`auto` | `oha` | `dprx-loadgen`)
- `DURATION=30` (default `15` seconds per scenario)
- `WARMUP=5` (default `3` seconds; runs a silent warmup pass before each `oha` measurement)
- `WORKERS=4` (default `4`)
- `OUT_MD=benches/results/custom.md` (default `benches/results/latest.md`)
- `PROXY_CPUS=0-3 LOADGEN_CPUS=4-7 UPSTREAM_CPUS=8-11`

What the script does:
1. Starts 3 instances of `benches/upstream` (pre-allocated static in-memory responses) pinned to `UPSTREAM_CPUS`.
2. Launches each proxy pinned to `PROXY_CPUS` (prefers native `nginx`; falls back to `docker run --network host --cpuset-cpus=... nginx:stable` on Debian/`glibc`).
3. Runs all scenarios using `oha` (`--no-tui -w --disable-compression --worker-threads 4 --output-format json`, preceded by a silent warmup pass) or `dprx-loadgen` pinned to `LOADGEN_CPUS`.
4. Writes the Markdown summary table to `OUT_MD` (`benches/results/latest.md`).

## Pitfalls Avoided (see [ADR 0006](../adr/0006-fair-nginx-benchmark-methodology.md))

- **Nginx HTTP/1.0 upstream default:** `benches/nginx.conf` explicitly enables `proxy_http_version 1.1;`, `proxy_set_header Connection "";`, `proxy_buffering off;`, and `keepalive 256;`.
- **`nginx:alpine` (`musl`):** uses `nginx:stable` (Debian/`glibc`) to match the host runtime.
- **CPU contention:** proxy, load generator, and upstreams run on disjoint CPU cores.
- **Docker bridge networking:** exclusively uses `--network host`.
- **Coordinated omission:** the `qps100k-c128` scenario runs `oha -q 100000 --latency-correction` to measure real tail latency under sustained load without closed-loop back-off masking stalls.

## Scenarios

| Scenario | Description | What It Measures |
| :--- | :--- | :--- |
| `small-c64` | `128 B`, Keep-Alive, 64 connections | Base latency and event-loop overhead |
| `small-c256` | `128 B`, Keep-Alive, 256 connections | Scaling and upstream pool contention |
| `64k-c128` | `64 KB`, Keep-Alive, 128 connections | Streaming throughput and backpressure |
| `close-c128` | `128 B`, `Connection: close`, 128 connections | `accept()`, `SO_REUSEPORT`, and TCP teardown cost |
| `lb-swrr-c256` | `128 B`, 3 upstreams SWRR `(5, 2, 1)`, 256 connections | Load balancer and multi-pool cost |
| `qps100k-c128` | `128 B`, Keep-Alive, 128 conns, fixed `100,000 req/s` (`oha -q --latency-correction`) | Open-loop SLA tail latency without coordinated omission (`oha` only) |

## Measured Results (`oha 1.17.0`, `0` Errors Across All 18 Runs)

Test environment:
- Linux x86_64 host (16 cores), `rustc 1.101.0`, `ulimit -n 524288`.
- Load generator: `oha 1.17.0` (`--no-tui -w --disable-compression --worker-threads 4`).
- `dprx` release: `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `mimalloc` (`3.2 MB` stripped binary).
- `nginx:stable` (Debian/`glibc`) with `--network host`, `--cpuset-cpus="0-3"`, `--ulimit nofile=65535:65535`.
- CPU pinning: `proxy=0-3`, `loadgen=4-7`, `upstream=8-11`.
- Duration: `10s` per scenario (`2s` warmup), `4` workers.

| Scenario | Proxy | req/s | MB/s | p50 (ms) | p95 (ms) | p99 (ms) | p99.9 (ms) | Errors | RSS |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `small-c64` | `dprx-mt` | 217,715 | 26.6 | 0.291 | 0.402 | 0.455 | 0.768 | 0 | 21.1MB |
| `small-c256` | `dprx-mt` | 227,486 | 27.8 | 1.121 | 1.562 | 1.784 | 2.095 | 0 | 34.2MB |
| `64k-c128` | `dprx-mt` | 67,708 | 4,231.7 | 1.861 | 2.735 | 3.214 | 4.242 | 0 | 69.1MB |
| `close-c128` | `dprx-mt` | 98,002 | 12.0 | 1.301 | 1.416 | 1.588 | 2.717 | 0 | 33.1MB |
| `lb-swrr-c256` | `dprx-mt` | 225,308 | 27.5 | 1.134 | 1.561 | 1.777 | 2.130 | 0 | 39.1MB |
| `qps100k-c128` | `dprx-mt` | 99,979 | 12.2 | 0.580 | 1.188 | 3.743 | 12.303 | 0 | 38.4MB |
| `small-c64` | `dprx-tpc` | 221,790 | 27.1 | 0.290 | 0.407 | 0.521 | 1.058 | 0 | 24.8MB |
| `small-c256` | `dprx-tpc` | 197,702 | 24.1 | 1.185 | 1.881 | 2.476 | 2.884 | 0 | 34.4MB |
| `64k-c128` | `dprx-tpc` | 57,594 | 3,599.6 | 2.065 | 3.272 | 3.667 | 4.529 | 0 | 77.2MB |
| `close-c128` | `dprx-tpc` | 84,486 | 10.3 | 1.514 | 1.658 | 2.133 | 4.481 | 0 | 58.7MB |
| `lb-swrr-c256` | `dprx-tpc` | 204,123 | 24.9 | 1.231 | 1.446 | 1.495 | 1.942 | 0 | 65.4MB |
| `qps100k-c128` | `dprx-tpc` | 99,978 | 12.2 | 0.659 | 1.105 | 1.534 | 14.727 | 0 | 64.6MB |
| `small-c64` | `nginx` | 300,572 | 36.7 | 0.196 | 0.339 | 0.359 | 0.438 | 0 | 12.25MiB |
| `small-c256` | `nginx` | 250,570 | 30.6 | 1.004 | 1.195 | 1.229 | 1.812 | 0 | 15.3MiB |
| `64k-c128` | `nginx` | 33,172 | 2,073.3 | 3.632 | 5.175 | 5.387 | 5.800 | 0 | 15.29MiB |
| `close-c128` | `nginx` | 87,285 | 10.7 | 1.487 | 1.615 | 1.682 | 2.185 | 0 | 15.24MiB |
| `lb-swrr-c256` | `nginx` | 240,480 | 29.4 | 1.043 | 1.231 | 1.475 | 2.204 | 0 | 15.62MiB |
| `qps100k-c128` | `nginx` | 99,982 | 12.2 | 0.821 | 10.731 | 13.366 | 15.516 | 0 | 16.59MiB |

## Before vs After Hot-Path Optimizations ([ADR 0007](../adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md))

Direct comparison of `dprx-mt` measured with **`dprx-loadgen`** between [`benches/results/baseline-v0.2.0.md`](../../benches/results/baseline-v0.2.0.md) and the optimized build (prior to switching the default generator to `oha`):

| Scenario | Baseline `dprx-mt` | Optimized `dprx-mt` | req/s Gain | `p99` Before → After |
| :--- | ---: | ---: | ---: | ---: |
| `small-c64` | 210,927 | **219,579** | **+4.1%** | 0.478 → **0.461 ms** |
| `small-c256` | 220,267 | **229,319** | **+4.1%** | 1.849 → **1.776 ms** |
| `64k-c128` | 62,686 | **63,344** | **+1.0%** | 3.385 → 3.398 ms |
| `close-c128` | 95,800 | **99,384** | **+3.7%** | 1.303 → **1.293 ms** |
| **`lb-swrr-c256`** | 181,590 | **223,686** | **+23.2%** | 2.230 → **1.824 ms (-18.2%)** |

## Technical Takeaways

1. **Streaming `64k-c128`:** `dprx-mt` reaches **4.23 GB/s (67,708 req/s)** vs **2.07 GB/s (33,172 req/s)** for Nginx (**2.04× faster**, p99 `3.21 ms` vs `5.39 ms`). Honest caveat: Nginx ran with `proxy_buffering off;` to match unbuffered streaming.
2. **Open-loop tail latency `qps100k-c128`:** Under sustained `100,000 req/s` with `oha --latency-correction`, **`dprx-tpc`** holds `p99 = 1.534 ms` and **`dprx-mt`** holds `p99 = 3.743 ms` (`p95` `1.105–1.188 ms`), compared to Nginx's `p95 = 10.731 ms` and `p99 = 13.366 ms` — highlighting how `dprx` avoids jitter stalls at high sustained rate.
3. **Ephemeral connections `close-c128`:** `dprx-mt` beats Nginx by **+12.3%** (`98,002` vs `87,285` req/s) with lower p99 latency (`1.59 ms` vs `1.68 ms`).
4. **Keep-Alive micro-payloads and Load Balancing:** `oha` exposes Nginx's peak edge on very small low-concurrency loops (`300.6k` vs `217.7k–221.8k` on `small-c64`), while under higher concurrency `dprx-mt` narrows the gap dramatically to **90.8%** (`small-c256`) and **93.7%** (`lb-swrr-c256`).
5. **Memory (RSS):** Nginx uses less RAM (`12–17 MiB`) compared to `dprx` (`21–77 MB`), which includes pre-reserved `mimalloc` arenas and streaming buffers for high concurrency.
