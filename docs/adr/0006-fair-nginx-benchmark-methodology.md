# ADR 0006: Fair Nginx Benchmark Methodology

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Many public benchmarks comparing new proxies against Nginx are skewed by mismatched defaults:
1. Nginx speaks **HTTP/1.0 without keep-alive** to upstreams unless explicitly configured otherwise, unfairly penalizing Nginx against a modern HTTP/1.1 proxy.
2. `nginx:alpine` images use `musl` (different allocator and libc behavior than `glibc`), distorting comparisons against `glibc`-linked host binaries.
3. Running proxy, load generator, and upstream on the same CPU cores creates artificial contention and inflated `p99` latency.
4. Docker bridge networking (`veth` + NAT/iptables) saturates the kernel before the proxy does.

## Decision

The suite in `benches/` enforces strict apples-to-apples rules:

1. **Explicit upstream keep-alive in Nginx:** `proxy_http_version 1.1;`, `proxy_set_header Connection "";`, `proxy_buffering off;`, and `keepalive 256;`.
2. **Matching logging and headers:** `access_log off;` in Nginx; `RUST_LOG=error` and `add_forwarded_headers = false` in `benches/dprx.toml`.
3. **Disjoint CPU pinning via `taskset` / `--cpuset-cpus`:**
   - `0-3`: proxy under test (`worker_processes 4` / `--workers 4`).
   - `4-7`: load generator (`oha` by default, including `-q` + `--latency-correction` for open-loop SLA latency without coordinated omission; `benches/loadgen` (`dprx-loadgen`) retained as a zero-dependency fallback).
   - `8-11`: synthetic Rust upstreams (`benches/upstream`, static in-memory responses).
4. **Native networking stack:** when native `nginx` is unavailable, run `docker run --network host --ulimit nofile=65535:65535 nginx:stable` (Debian/`glibc`, never `alpine`/`musl`).
5. **Six reproducible scenarios:** `128 B` keep-alive (`c=64` and `c=256`), `64 KB` streaming (`c=128`), ephemeral `Connection: close` (`c=128`), 3-upstream Smooth WRR load balancing (`c=256`), and open-loop fixed-rate `100,000 req/s` (`qps100k-c128`, `oha` only).

## Consequences

- **Positive:** reproducible with a single command (`./benches/run_bench.sh`), fair, and technically defensible without configuration tricks.
- **Negative:** focuses on loopback HTTP/1.1 proxy overhead; TLS and HTTP/2 require dedicated benchmarks in the future.
