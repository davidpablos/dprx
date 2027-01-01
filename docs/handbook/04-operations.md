# 04. Operations, Signals, and Linux Tuning

## POSIX Signals

| Signal | Action |
| :--- | :--- |
| `SIGTERM` / `SIGINT` | **Graceful shutdown:** closes HTTP and HTTPS listeners, stops accepting new connections, calls `graceful_shutdown()` on every active HTTP/1.1 and HTTP/2 connection, and waits up to `shutdown_timeout_secs`. |
| `SIGHUP` | **Hot reload:** re-validates `dprx.toml`, reloads TLS PEM certificates/keys from disk, updates `[pool]` settings via `ReloadableClient`, and publishes the new snapshot via `ArcSwap` without interrupting in-flight requests. |

## Observability

### Structured Logs (`tracing`)
Controlled via `RUST_LOG`:
- **Production / Benchmark:** `RUST_LOG=error` (zero log I/O on the hot path).
- **Standard operation:** `RUST_LOG=info` (startup, reloads, health check state transitions, and shutdown).
- **Debugging:** `RUST_LOG=debug` (individual upstream errors, rejected connections, TLS handshake errors, and upgrade events).

### Prometheus Metrics (`metrics_listen`)
When `metrics_listen = "127.0.0.1:9100"` is set, `dprx` enables the lock-free sharded latency histogram and exposes:
- `GET /healthz` → `200 OK` (`ok\n`)
- `GET /metrics` → Prometheus text exposition format:
  - `dprx_requests_total`
  - `dprx_responses_total{class="2xx"|"4xx"|"5xx"}`
  - `dprx_upstream_errors_total`
  - `dprx_upstream_timeouts_total`
  - `dprx_retries_total`
  - `dprx_rejected_connections_total`
  - `dprx_rate_limited_total`
  - `dprx_compressed_responses_total`
  - `dprx_active_connections`
  - `dprx_upgrades_total`
  - `dprx_tls_handshakes_total`
  - `dprx_tls_handshake_errors_total`
  - `dprx_acme_cert_renewals_total`
  - `dprx_config_reloads_total`
  - `dprx_request_duration_seconds_bucket` / `_sum` / `_count` (10 buckets from `0.5 ms` to `1 s` + `+Inf`)
  - Per-upstream labeled metrics (preserved across `SIGHUP` reloads):
    - `dprx_upstream_requests_total{upstream="<name>"}`
    - `dprx_upstream_responses_total{upstream="<name>",class="2xx"|"4xx"|"5xx"}`
    - `dprx_upstream_pool_errors_total{upstream="<name>"}`
    - `dprx_upstream_pool_timeouts_total{upstream="<name>"}`
    - `dprx_upstream_healthy_backends{upstream="<name>"}`
    - `dprx_upstream_total_backends{upstream="<name>"}`

## Recommended Linux Tuning

```bash
# File descriptor limit (each proxied connection uses up to 2 FDs)
ulimit -n 65535

# Maximum accept() queue and network backlog (requires root)
sudo sysctl -w net.core.somaxconn=65535
sudo sysctl -w net.ipv4.tcp_max_syn_backlog=16384
sudo sysctl -w net.ipv4.ip_local_port_range="10240 65535"
sudo sysctl -w net.ipv4.tcp_tw_reuse=1
```

## Deploying with `systemd`

A hardened `systemd` unit is provided in [`deploy/dprx.service`](../../deploy/dprx.service). It binds ports `80`/`443` via `CAP_NET_BIND_SERVICE` without running as `root`, validates `dprx.toml` before startup, and supports zero-downtime `systemctl reload dprx` (`SIGHUP`):

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin dprx
sudo mkdir -p /etc/dprx /var/lib/dprx/acme
sudo chown -R dprx:dprx /var/lib/dprx
sudo cp target/release/dprx /usr/local/bin/dprx
sudo cp dprx.example.toml /etc/dprx/dprx.toml
sudo cp deploy/dprx.service /etc/systemd/system/dprx.service
sudo systemctl daemon-reload
sudo systemctl enable --now dprx
```
