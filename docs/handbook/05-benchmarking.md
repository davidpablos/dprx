# 05. Comparative Benchmarking vs Nginx and `rxh`

## Goal

Compare **`dprx` (multi-thread)**, **`dprx` (thread-per-core)**, **Nginx (`nginx:stable`)**, and **`rxh` (Antonio Sarosi)** reproducibly, fairly, and without configuration bias.

## How to Run

```bash
cargo build --release --workspace
./benches/run_bench.sh
```

Optional environment variables:
- `DURATION=30` (default `15` seconds per scenario)
- `WARMUP=5` (default `3` seconds)
- `WORKERS=4` (default `4`)
- `INCLUDE_RXH=0` (default `1`: clones and builds `antoniosarosi/rxh` into `benches/.cache/rxh`, ignored by Git, stripping only the two `#![feature(...)]` gates already stabilized in Rust 1.70/1.76)
- `PROXY_CPUS=0-3 LOADGEN_CPUS=4-7 UPSTREAM_CPUS=8-11`

What the script does:
1. Starts 3 instances of `benches/upstream` (pre-allocated static in-memory responses) pinned to `UPSTREAM_CPUS`.
2. Launches each proxy pinned to `PROXY_CPUS` (prefers native `nginx`; falls back to `docker run --network host --cpuset-cpus=... nginx:stable` on Debian/`glibc`).
3. Runs all 5 scenarios using `benches/loadgen` (log-linear microsecond histogram) pinned to `LOADGEN_CPUS`.
4. Writes the Markdown summary table to `benches/results/latest.md`.

## Pitfalls Avoided (see [ADR 0006](../adr/0006-fair-nginx-benchmark-methodology.md))

- **Nginx HTTP/1.0 upstream default:** `benches/nginx.conf` explicitly enables `proxy_http_version 1.1;`, `proxy_set_header Connection "";`, `proxy_buffering off;`, and `keepalive 256;`.
- **`nginx:alpine` (`musl`):** uses `nginx:stable` (Debian/`glibc`) to match the host runtime.
- **CPU contention:** proxy, load generator, and upstreams run on disjoint CPU cores.
- **Docker bridge networking:** exclusively uses `--network host`.

## Scenarios

| Scenario | Description | What It Measures |
| :--- | :--- | :--- |
| `small-c64` | `128 B`, Keep-Alive, 64 connections | Base latency and event-loop overhead |
| `small-c256` | `128 B`, Keep-Alive, 256 connections | Scaling and upstream pool contention |
| `64k-c128` | `64 KB`, Keep-Alive, 128 connections | Streaming throughput and backpressure |
| `close-c128` | `128 B`, `Connection: close`, 128 connections | `accept()`, `SO_REUSEPORT`, and TCP teardown cost |
| `lb-swrr-c256` | `128 B`, 3 upstreams SWRR `(5, 2, 1)`, 256 connections | Load balancer and multi-pool cost |

## Measured Results (4 Proxies, `0` Errors Across All 20 Runs)

Test environment:
- Linux x86_64 host (16 cores), `rustc 1.101.0`, `ulimit -n 524288`.
- `dprx` release: `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `mimalloc` (`3.2 MB` stripped binary).
- `nginx:stable` (Debian/`glibc`) with `--network host`, `--cpuset-cpus="0-3"`, `--ulimit nofile=65535:65535`.
- `rxh` (`antoniosarosi/rxh`, `cargo build --release`, `stdout` redirected to `/dev/null`).
- CPU pinning: `proxy=0-3`, `loadgen=4-7`, `upstream=8-11`.
- Duration: `10s` per scenario (`2s` warmup), `4` workers.

| Scenario | Proxy | req/s | MB/s | p50 (ms) | p95 (ms) | p99 (ms) | p99.9 (ms) | Errors | RSS |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `small-c64` | `dprx-mt` | 219,579 | 26.8 | 0.288 | 0.401 | 0.461 | 0.659 | 0 | 21.2MB |
| `small-c256` | `dprx-mt` | 229,319 | 28.0 | 1.112 | 1.557 | 1.776 | 2.037 | 0 | 33.6MB |
| `64k-c128` | `dprx-mt` | 63,344 | 3,959.0 | 1.999 | 2.910 | 3.398 | 4.040 | 0 | 68.4MB |
| `close-c128` | `dprx-mt` | 99,384 | 12.1 | 0.669 | 1.061 | 1.293 | 1.821 | 0 | 30.5MB |
| `lb-swrr-c256` | `dprx-mt` | 223,686 | 27.3 | 1.141 | 1.584 | 1.824 | 2.250 | 0 | 36.7MB |
| `small-c64` | `dprx-tpc` | 214,675 | 26.2 | 0.301 | 0.369 | 0.386 | 0.449 | 0 | 22.6MB |
| `small-c256` | `dprx-tpc` | 208,749 | 25.5 | 1.183 | 1.508 | 1.976 | 2.472 | 0 | 38.4MB |
| `64k-c128` | `dprx-tpc` | 53,512 | 3,344.5 | 2.183 | 4.043 | 4.573 | 5.092 | 0 | 79.2MB |
| `close-c128` | `dprx-tpc` | 84,516 | 10.3 | 0.796 | 1.400 | 1.894 | 4.307 | 0 | 47.3MB |
| `lb-swrr-c256` | `dprx-tpc` | 198,706 | 24.3 | 1.291 | 1.654 | 2.013 | 3.344 | 0 | 43.5MB |
| `small-c64` | `nginx` | 251,252 | 30.7 | 0.248 | 0.283 | 0.729 | 0.904 | 0 | 13.27MiB |
| `small-c256` | `nginx` | 253,177 | 30.9 | 1.016 | 1.134 | 1.288 | 1.978 | 0 | 15.46MiB |
| `64k-c128` | `nginx` | 31,474 | 1,967.2 | 4.003 | 4.816 | 5.266 | 5.569 | 0 | 15.87MiB |
| `close-c128` | `nginx` | 86,473 | 10.6 | 0.754 | 1.206 | 1.486 | 2.740 | 0 | 15.55MiB |
| `lb-swrr-c256` | `nginx` | 235,408 | 28.7 | 1.014 | 1.330 | 1.738 | 2.335 | 0 | 17.14MiB |
| `small-c64` | `rxh` | 16,612 | 2.0 | 0.925 | 20.850 | 25.600 | 31.070 | 0 | 6.5MB |
| `small-c256` | `rxh` | 16,251 | 2.0 | 4.500 | 78.900 | 102.000 | 126.000 | 0 | 11.9MB |
| `64k-c128` | `rxh` | 3,086 | 192.9 | 41.150 | 43.030 | 44.200 | 46.350 | 0 | 12.0MB |
| `close-c128` | `rxh` | 53,708 | 6.6 | 2.207 | 3.174 | 3.658 | 4.286 | 0 | 11.9MB |
| `lb-swrr-c256` | `rxh` | 25,212 | 3.1 | 4.082 | 55.900 | 76.010 | 94.300 | 0 | 13.8MB |

## Before vs After Hot-Path Optimizations ([ADR 0007](../adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md))

Direct comparison of `dprx-mt` between [`benches/results/baseline-v0.2.0.md`](../../benches/results/baseline-v0.2.0.md) and the optimized build:

| Scenario | Baseline `dprx-mt` | Optimized `dprx-mt` | req/s Gain | `p99` Before → After |
| :--- | ---: | ---: | ---: | ---: |
| `small-c64` | 210,927 | **219,579** | **+4.1%** | 0.478 → **0.461 ms** |
| `small-c256` | 220,267 | **229,319** | **+4.1%** | 1.849 → **1.776 ms** |
| `64k-c128` | 62,686 | **63,344** | **+1.0%** | 3.385 → 3.398 ms |
| `close-c128` | 95,800 | **99,384** | **+3.7%** | 1.303 → **1.293 ms** |
| **`lb-swrr-c256`** | 181,590 | **223,686** | **+23.2%** | 2.230 → **1.824 ms (-18.2%)** |

## Technical Takeaways

1. **`dprx` vs `nginx:stable`:**
   - **Streaming `64k-c128`:** `dprx-mt` reaches **3.96 GB/s (63,344 req/s)** vs **1.97 GB/s (31,474 req/s)** for Nginx (**2.01× faster**, p99 `3.40 ms` vs `5.27 ms`). Honest caveat: Nginx ran with `proxy_buffering off;` to match unbuffered streaming.
   - **Ephemeral connections `close-c128`:** `dprx-mt` beats Nginx by **+14.9%** (`99,384` vs `86,473` req/s) with lower p99 latency (`1.29 ms` vs `1.49 ms`).
   - **Keep-Alive micro-payloads and Load Balancing:** `dprx-mt` hits **87.4%** (`small-c64`), **90.6%** (`small-c256`), and **95.0%** (`lb-swrr-c256`) of Nginx's throughput.
   - **Tail latency on `small-c64`:** `dprx-tpc` achieved lower `p99` (`0.386 ms`) and `p99.9` (`0.449 ms`) than Nginx (`0.729 ms` and `0.904 ms`).
2. **Why `rxh` sits around ~16k req/s (and why it's a great lesson):**
   - This harness reproduces almost verbatim the **~15,000 req/s** shown in Antonio Sarosi's YouTube video (`16,612 req/s` on `small-c64`).
   - **No upstream keep-alive pool:** `rxh/src/service/proxy.rs` runs `TcpStream::connect(to)` + HTTP handshake on every single request, paying the full 3-way handshake and teardown cost per request.
   - **No `TCP_NODELAY`:** on `64k-c128`, `rxh` hits a `p50` of **`41.15 ms`** — the textbook signature of **Nagle + delayed ACK (40 ms)** on Linux.
   - **Unconditional per-request logging to `stdout`:** `rxh` prints one line per request with no flag to disable it (even with `stdout` redirected to `/dev/null`, it still executes `write(1, ...)` under the global `stdout` lock).
   - **Per-request extras:** always injects `Forwarded` (disabled in `dprx` and `nginx` for parity in this benchmark) and wraps every response in `BoxBody`.
3. **Memory (RSS):** Nginx and `rxh` use less RAM (`13–17 MiB` and `6.5–13.8 MB` respectively) compared to `dprx` (`21–79 MB`), which includes pre-reserved `mimalloc` arenas and streaming buffers for high concurrency.
