# 04. Operaciones, Señales y Tuning en Linux

## Señales POSIX

| Señal | Acción |
| :--- | :--- |
| `SIGTERM` / `SIGINT` | **Graceful shutdown**: cierra los listeners, deja de aceptar nuevas conexiones, llama a `graceful_shutdown()` sobre cada conexión HTTP/1.1 en curso y espera hasta `shutdown_timeout_secs`. |
| `SIGHUP` | **Hot reload**: revalida `dprx.toml` y publica el nuevo snapshot vía `ArcSwap` sin interrumpir peticiones activas. |

## Observabilidad

### Logs estructurados (`tracing`)
Controlados mediante `RUST_LOG`:
- **Producción / Benchmark:** `RUST_LOG=error` (cero I/O de log en el *hot path*).
- **Operación estándar:** `RUST_LOG=info` (arranque, recargas, cambios de estado en health checks y shutdown).
- **Depuración:** `RUST_LOG=debug` (errores individuales de upstream o upgrades).

### Métricas Prometheus (`metrics_listen`)
Cuando se configura `metrics_listen = "127.0.0.1:9100"`, `dprx` expone:
- `GET /healthz` → `200 OK` (`ok\n`)
- `GET /metrics` → formato exposición Prometheus:
  - `dprx_requests_total`
  - `dprx_responses_total{class="2xx"|"4xx"|"5xx"}`
  - `dprx_upstream_errors_total`
  - `dprx_upstream_timeouts_total`
  - `dprx_active_connections`
  - `dprx_upgrades_total`
  - `dprx_config_reloads_total`

## Tuning recomendado en Linux

```bash
# Límite de descriptores de fichero (cada conexión proxificada usa hasta 2 FDs)
ulimit -n 65535

# Cola máxima de accept() y backlog de red (requiere root)
sudo sysctl -w net.core.somaxconn=65535
sudo sysctl -w net.ipv4.tcp_max_syn_backlog=16384
sudo sysctl -w net.ipv4.ip_local_port_range="10240 65535"
sudo sysctl -w net.ipv4.tcp_tw_reuse=1
```
