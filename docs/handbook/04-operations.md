# 04. Operations, Signals, and Linux Tuning

## POSIX Signals

| Signal | Action |
| :--- | :--- |
| `SIGTERM` / `SIGINT` | **Graceful shutdown:** closes listeners, stops accepting new connections, calls `graceful_shutdown()` on every active HTTP/1.1 connection, and waits up to `shutdown_timeout_secs`. |
| `SIGHUP` | **Hot reload:** re-validates `dprx.toml` and publishes the new snapshot via `ArcSwap` without interrupting in-flight requests. |

## Observability

### Structured Logs (`tracing`)
Controlled via `RUST_LOG`:
- **Production / Benchmark:** `RUST_LOG=error` (zero log I/O on the hot path).
- **Standard operation:** `RUST_LOG=info` (startup, reloads, health check state transitions, and shutdown).
- **Debugging:** `RUST_LOG=debug` (individual upstream errors and upgrade events).

### Prometheus Metrics (`metrics_listen`)
When `metrics_listen = "127.0.0.1:9100"` is set, `dprx` exposes:
- `GET /healthz` → `200 OK` (`ok\n`)
- `GET /metrics` → Prometheus text exposition format:
  - `dprx_requests_total`
  - `dprx_responses_total{class="2xx"|"4xx"|"5xx"}`
  - `dprx_upstream_errors_total`
  - `dprx_upstream_timeouts_total`
  - `dprx_active_connections`
  - `dprx_upgrades_total`
  - `dprx_config_reloads_total`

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
