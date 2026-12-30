# 05. Comparative Benchmarking vs Nginx

## Goal

Compare **`dprx` (multi-thread)**, **`dprx` (thread-per-core)**, and **Nginx (`nginx:stable`)** reproducibly, fairly, and without configuration or thermal bias.

## Load Generator (`oha` Default, `dprx-loadgen` Fallback)

`benches/run_bench.sh` uses **`oha`** as the default load generator for independent validation and open-loop latency correction (`-q` + `--latency-correction` to eliminate *coordinated omission*). If `oha` is not installed (or when `LOADGEN=dprx-loadgen` is set), the script falls back automatically to the built-in zero-dependency Rust generator `benches/loadgen` (`dprx-loadgen`).

```bash
# Default: 3 Latin-square interleaved rounds using `oha` (falls back to `dprx-loadgen`)
cargo build --release --workspace
./benches/run_bench.sh

# Customize runs, duration, cooldown, or load generator
RUNS=3 DURATION=5 WARMUP=2 COOLDOWN=1 ./benches/run_bench.sh
LOADGEN=dprx-loadgen ./benches/run_bench.sh
```

Optional environment variables:
- `LOADGEN=auto` (`auto` | `oha` | `dprx-loadgen`)
- `RUNS=3` (default `3` interleaved rounds per scenario; reports exact median + spread)
- `DURATION=10` (default `10` seconds per run)
- `WARMUP=2` (default `2` seconds silent warmup pass before each `oha` measurement)
- `COOLDOWN=1` (default `1` second pause between runs for thermal and `TIME_WAIT` hygiene)
- `WORKERS=4` (default `4`)
- `OUT_MD=benches/results/custom.md` (default `benches/results/latest.md`)
- `PROXY_CPUS=0-3 LOADGEN_CPUS=4-7 UPSTREAM_CPUS=8-11`

## Fairness Methodology & Pitfalls Avoided (see [ADR 0006](../adr/0006-fair-nginx-benchmark-methodology.md))

1. **Fair production `benches/nginx.conf`:**
   - Explicit HTTP/1.1 keep-alive to upstreams (`proxy_http_version 1.1;`, `proxy_set_header Connection "";`, `keepalive 256;`).
   - Explicit **`keepalive_requests 1000000;`** inside every `upstream {}` block (Nginx defaults to `1000` inside `upstream`, which otherwise forces upstream TCP reconnects every 1,000 requests).
   - **`proxy_buffering on;`** with `64k` buffers (`proxy_buffer_size 64k; proxy_buffers 8 64k; proxy_busy_buffers_size 64k;`). Using `proxy_buffering off;` was empirically verified to handicap Nginx by **3.4×** on `64k-c128` (`36k` vs `125k req/s`).
2. **Latin-square interleaved rounds (thermal bias elimination):**
   - On laptop CPUs (such as Intel i7-13620H with PL2→PL1 Turbo decay), running all scenarios for one proxy first (cold heatsink) and Nginx last (heat-soaked) skews results significantly.
   - `run_bench.sh` rotates target order on every round (`R1: mt→tpc→nginx`, `R2: tpc→nginx→mt`, `R3: nginx→mt→tpc`) and reports the **median** plus **spread** (`±%` for throughput, `min–max` `p99` range for `qps100k-c128`).
3. **Verified non-bottlenecking upstream ceiling (`up1 --workers 4`):**
   - Direct `oha` → `up1` (no proxy) measured **`488,845 req/s`** on `small-c64` and **`184,482 req/s` (`11.53 GB/s`)** on `64k-c128` — well above both proxies.
4. **Symmetric `VmRSS` accounting:**
   - Sums `/proc/<pid>/status` `VmRSS` across master + all worker processes identically for both native processes and Docker containers (avoiding cgroup page-cache distortion from `docker stats` and avoiding master-only under-counting on native `nginx`).
5. **Verified Docker `--network host` parity:**
   - Uses `nginx:stable` (Debian/`glibc`, never `alpine`/`musl`).
   - Docker default `seccomp` vs `--security-opt seccomp=unconfined` was measured at `300,085` vs `300,671 req/s` (`0.2%` delta — negligible).
6. **Host environment caveats:**
   - Measured on a 16-thread Intel Core i7-13620H (`0-11` P-cores with SMT, `12-15` E-cores; `0-3` proxy, `4-7` loadgen, `8-11` upstreams — all on symmetric P-cores) running Linux with `scaling_governor = powersave`.
   - Under `powersave`, even direct `oha -q 100000 --latency-correction` against `up1` (no proxy) can exhibit occasional OS scheduling spikes (`p99` observed between `1.28 ms` and `12.66 ms`), which is why 3 interleaved rounds with spread reporting are used.

## Scenarios

| Scenario | Description | What It Measures |
| :--- | :--- | :--- |
| `small-c64` | `128 B`, Keep-Alive, 64 connections | Base latency and event-loop overhead |
| `small-c256` | `128 B`, Keep-Alive, 256 connections | Scaling and upstream pool contention |
| `64k-c128` | `64 KB`, Keep-Alive, 128 connections | Large payload throughput and buffer efficiency |
| `close-c128` | `128 B`, `Connection: close`, 128 connections | `accept()`, `SO_REUSEPORT`, and TCP teardown cost |
| `lb-swrr-c256` | `128 B`, 3 upstreams SWRR `(5, 2, 1)`, 256 connections | Load balancer and multi-pool cost |
| `qps100k-c128` | `128 B`, Keep-Alive, 128 conns, fixed `100,000 req/s` (`oha -q --latency-correction`) | Open-loop SLA tail latency without coordinated omission (`oha` only) |

## Measured Results (`oha 1.17.0`, 3 Interleaved Runs, `0` Errors Across All 54 Runs)

Test environment:
- Intel Core i7-13620H (16 threads, `scaling_governor = powersave`), Linux x86_64, `rustc 1.101.0`, `ulimit -n 524288`.
- Load generator: `oha 1.17.0` (`--no-tui -w --disable-compression --worker-threads 4`).
- `dprx` release: `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `mimalloc` (`3.2 MB` stripped binary).
- `nginx:stable` (`nginx/1.30.9`, Debian/`glibc`) with `--network host`, `--cpuset-cpus="0-3"`, `--ulimit nofile=65535:65535`, `proxy_buffering on` + `64k` buffers + `upstream keepalive_requests 1000000`.
- CPU pinning: `proxy=0-3`, `loadgen=4-7`, `upstream=8-11` (`up1` 4 workers, `up2`/`up3` 2 workers).
- Parameters: `RUNS=3`, `DURATION=5s`, `WARMUP=2s`, `COOLDOWN=1s`, `WORKERS=4`.

| Scenario | Proxy | req/s (med) | Spread | MB/s | p50 (ms) | p95 (ms) | p99 (ms) | p99.9 (ms) | Errors | RSS |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `small-c64` | `dprx-mt` | 212,312 | ±1.0% | 25.9 | 0.295 | 0.417 | 0.522 | 0.917 | 0 | 21.2MB |
| `small-c64` | `dprx-tpc` | 236,890 | ±2.3% | 28.9 | 0.253 | 0.381 | 0.778 | 0.986 | 0 | 22.9MB |
| `small-c64` | `nginx` | 294,663 | ±5.2% | 36.0 | 0.222 | 0.281 | 0.654 | 0.843 | 0 | 33.2MB |
| `small-c256` | `dprx-mt` | 198,056 | ±1.6% | 24.2 | 1.280 | 1.861 | 2.131 | 2.462 | 0 | 33.3MB |
| `small-c256` | `dprx-tpc` | 216,280 | ±0.7% | 26.4 | 1.167 | 1.524 | 1.604 | 2.440 | 0 | 34.4MB |
| `small-c256` | `nginx` | 248,518 | ±0.4% | 30.3 | 1.008 | 1.346 | 1.581 | 1.961 | 0 | 35.8MB |
| `64k-c128` | `dprx-mt` | 64,203 | ±1.7% | 4,012.7 | 1.953 | 2.870 | 3.337 | 3.958 | 0 | 57.1MB |
| `64k-c128` | `dprx-tpc` | 55,389 | ±0.7% | 3,461.8 | 2.259 | 3.046 | 3.385 | 4.116 | 0 | 65.8MB |
| `64k-c128` | `nginx` | 103,078 | ±1.1% | 6,442.4 | 1.236 | 1.734 | 2.180 | 3.432 | 0 | 34.5MB |
| `close-c128` | `dprx-mt` | 86,104 | ±1.9% | 10.5 | 1.467 | 1.727 | 1.839 | 2.863 | 0 | 22.8MB |
| `close-c128` | `dprx-tpc` | 87,054 | ±1.3% | 10.6 | 1.453 | 1.712 | 2.572 | 4.991 | 0 | 37.9MB |
| `close-c128` | `nginx` | 90,913 | ±0.4% | 11.1 | 1.377 | 1.657 | 1.754 | 2.581 | 0 | 33.5MB |
| `lb-swrr-c256` | `dprx-mt` | 195,940 | ±1.6% | 23.9 | 1.294 | 1.870 | 2.131 | 2.504 | 0 | 35.1MB |
| `lb-swrr-c256` | `dprx-tpc` | 209,980 | ±0.8% | 25.6 | 1.194 | 1.512 | 1.700 | 2.254 | 0 | 39.6MB |
| `lb-swrr-c256` | `nginx` | 232,388 | ±3.8% | 28.4 | 1.075 | 1.279 | 1.567 | 2.207 | 0 | 35.5MB |
| `qps100k-c128` | `dprx-mt` | 99,944 | p99 4.8–7.6ms | 12.2 | 0.728 | 3.004 | 6.246 | 8.542 | 0 | 24.9MB |
| `qps100k-c128` | `dprx-tpc` | 99,940 | p99 1.4–2.3ms | 12.2 | 0.642 | 1.133 | 1.765 | 4.147 | 0 | 28.8MB |
| `qps100k-c128` | `nginx` | 99,948 | p99 9.2–10.2ms | 12.2 | 0.714 | 6.960 | 10.050 | 12.601 | 0 | 34.0MB |

## Before vs After Hot-Path Optimizations ([ADR 0007](../adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md))

Direct comparison of `dprx-mt` measured with **`dprx-loadgen`** between [`benches/results/baseline-v0.2.0.md`](../../benches/results/baseline-v0.2.0.md) and the optimized build (prior to upgrading `run_bench.sh` to `oha` + 3× interleaved medians):

| Scenario | Baseline `dprx-mt` | Optimized `dprx-mt` | req/s Gain | `p99` Before → After |
| :--- | ---: | ---: | ---: | ---: |
| `small-c64` | 210,927 | **219,579** | **+4.1%** | 0.478 → **0.461 ms** |
| `small-c256` | 220,267 | **229,319** | **+4.1%** | 1.849 → **1.776 ms** |
| `64k-c128` | 62,686 | **63,344** | **+1.0%** | 3.385 → 3.398 ms |
| `close-c128` | 95,800 | **99,384** | **+3.7%** | 1.303 → **1.293 ms** |
| **`lb-swrr-c256`** | 181,590 | **223,686** | **+23.2%** | 2.230 → **1.824 ms (-18.2%)** |

## Technical Takeaways

1. **Nginx leads all 5 raw throughput scenarios** — as expected from a mature C proxy:
   - `dprx-tpc` reaches **80.4%** (`small-c64`), **87.0%** (`small-c256`), **90.4%** (`lb-swrr-c256`), and **95.8%** (`close-c128`) of Nginx's throughput with tight `±0.7%–±2.3%` spread.
   - On `64k-c128`, Nginx with `proxy_buffering on` + `64k` buffers achieves **6.44 GB/s (`103,078 req/s`)** vs `dprx-mt`'s **4.01 GB/s (`64,203 req/s`, `62.3%`)** because buffering reads/writes 64 KB in single large buffers rather than smaller streaming chunks.
2. **Interleaving revealed the true `dprx-tpc` vs `dprx-mt` winner:**
   - Once laptop thermal bias was removed by Latin-square interleaving, **`dprx-tpc` beat `dprx-mt` in 5 of 6 scenarios** (`small-c64` +11.6%, `small-c256` +9.2%, `lb-swrr-c256` +7.2%, `close-c128` +1.1%, and `qps100k-c128` `p99` 3.5× lower), thanks to its thread-local upstream pools and `SO_REUSEPORT`.
   - **`dprx-mt` wins `64k-c128` (+15.9%)**, where Tokio work-stealing balances heavy 64 KB stream draining across cores.
3. **Sustained SLA tail latency (`qps100k-c128`):**
   - Across all 3 interleaved rounds at `100,000 req/s` with `--latency-correction`, **`dprx-tpc`** consistently held **`p95 = 1.133 ms`** and **`p99 = 1.765 ms` (`1.4–2.3 ms`)**, ahead of both `dprx-mt` (`p99 = 6.246 ms`, `4.8–7.6 ms`) and `nginx` (`p95 = 6.960 ms`, `p99 = 10.050 ms`, `9.2–10.2 ms`).
4. **Symmetric `VmRSS`:**
   - Measuring master + all workers identically via `/proc/<pid>/status` shows `dprx` (`21–39 MB`) uses equal or less memory than Nginx (`33–36 MB`, including 4 workers' 64 KB proxy buffer pools) on small payloads, while Nginx remains leaner under heavy 64 KB concurrency (`34.5 MB` vs `57–66 MB`).
