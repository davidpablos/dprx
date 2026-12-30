# 06. Guía de pruebas (Unitarias e Integración)

La suite de pruebas de `dprx` está diseñada para ser **rápida, determinista y autónoma**: no requiere Docker, Nginx ni puertos fijos. Cada test de integración levanta su propio proxy `dprx` y sus propios upstreams reales sobre `127.0.0.1:0` (puertos efímeros asignados por el kernel).

## Cómo ejecutar las pruebas

```bash
# Toda la suite (unitarias + integración)
cargo test --workspace

# Solo tests unitarios de la librería
cargo test --lib

# Solo un test de integración concreto con salida visible
cargo test --test integration least_connections_routes_around_slow_backend -- --nocapture

# Documentación interactiva generada desde los docstrings Rustdoc
cargo doc --no-deps --open
```

## Mapa de tests unitarios (18 tests)

| Módulo | Test | Qué garantiza |
| :--- | :--- | :--- |
| `config::mod` | `valid_minimal_config_parses_and_validates` | Valores por defecto y parseo TOML mínimo. |
| `config::mod` | `unknown_upstream_reference_fails` | Una ruta no puede apuntar a un upstream inexistente. |
| `config::mod` | `zero_weight_fails_validation` | Rechaza pesos `0` en targets. |
| `config::mod` | `invalid_authority_fails_validation` | Rechaza URLs completas con esquema/path en `target.address`. |
| `config::mod` | `duplicate_route_fails_validation` | Normaliza host (case-insensitive) y `/` final antes de detectar duplicados. |
| `metrics::mod` | `sharded_metrics_aggregate_accurately_across_threads` | 8 hilos incrementan en paralelo y `aggregate()` suma exactamente `4000` sin pérdida ni contención. |
| `balancer::mod` | `tracked_selection_decrements_on_drop_and_untracked_does_not` | `Selection::untracked` no toca `active_conns`; `Selection::tracked` sube y vuelve a `0` al hacer `drop`. |
| `balancer::mod` | `passive_failure_ejects_and_recovers` | Expulsión tras `max_fails` fallos y re-admisión *half-open* tras el timeout. |
| `balancer::round_robin` | `cycles_evenly_and_skips_unhealthy` | Secuencia circular uniforme y omisión inmediata de nodos *unhealthy*. |
| `balancer::smooth_wrr` | `matches_exact_nginx_swrr_sequence` | Verifica la secuencia exacta de Nginx para `(5, 1, 1)` → `[A, A, B, A, C, A, A]`. |
| `balancer::smooth_wrr` | `dynamic_fallback_preserves_weights_when_backend_down` | Cuando cae un nodo, el fallback dinámico mantiene la proporción `20:10` entre pesos `2:1`. |
| `balancer::least_conn` | `picks_least_loaded_backend_and_recovers_on_drop` | Enruta al backend menos cargado y re-balancea en cuanto cae el guardia RAII. |
| `router::mod` | `respects_prefix_boundaries_and_host_routing` | Virtual hosts case-insensitive sin puerto y frontera de prefijo (`/api` ≠ `/apiv2`). |
| `router::mod` | `strip_port_handles_ipv4_domain_and_ipv6` | Quita `:puerto` en dominios, IPv4 e IPv6 `[::1]:8080` sin allocar. |
| `proxy::mod` | `builds_upstream_uri_with_and_without_strip_prefix` | Conserva query strings y normaliza `/v1?a=1` → `/?a=1` al quitar prefijo. |
| `proxy::headers` | `strips_standard_and_connection_nominated_headers` | Elimina cabeceras RFC 9110 y cabeceras nominadas dentro de `Connection`. |
| `proxy::headers` | `preserves_upgrade_headers_when_upgrading` | Mantiene `Connection: Upgrade` y `Upgrade` cuando hay *upgrade* activo. |
| `proxy::headers` | `appends_forwarded_and_x_forwarded_for` | Añade IP a la cadena `X-Forwarded-For`, genera `Forwarded` (RFC 7239) y `Via: 1.1 dprx`. |

## Mapa de tests de integración end-to-end (`tests/integration.rs`, 13 tests)

1. **`forwards_get_and_large_streaming_post`:** verifica `GET` normal y un `POST` de **4 MB** verificando integridad byte a byte.
2. **`reuses_keep_alive_connection`:** envía 5 peticiones secuenciales por un único socket TCP comprobando *keep-alive* real.
3. **`routes_by_host_prefix_strip_and_404`:** valida host virtual con puerto (`API.LOCAL:8080` → `api.local`), `strip_prefix = true`, ruta por defecto y `404 Not Found`.
4. **`strips_hop_by_hop_and_adds_forwarded_headers`:** comprueba qué cabeceras recibe exactamente el upstream real (no solo la función aislada).
5. **`weighted_round_robin_distributes_according_to_weights`:** 80 peticiones sobre pesos `(5, 2, 1)` → exactamente `50`, `20` y `10`.
6. **`least_connections_routes_around_slow_backend`:** lanza 8 peticiones concurrentes contra un backend rápido y uno lento (`200 ms`); comprueba que el rápido absorbe la mayoría y que `active_conns` vuelve a `0` al terminar.
7. **`passive_failover_and_504_timeout_and_503_all_down`:** provoca `502` contra un puerto cerrado, verifica expulsión pasiva, failover al nodo sano y `503` cuando el único nodo está caído.
8. **`gateway_timeout_returns_504`:** backend más lento que `request_timeout_ms` devuelve `504 Gateway Timeout`.
9. **`http_101_upgrade_tunnels_bidirectionally`:** negocia `HTTP/1.1 101 Switching Protocols` y verifica eco bidireccional de bytes en bruto sobre el túnel.
10. **`graceful_shutdown_completes_in_flight_request`:** dispara shutdown en mitad de una petición de `250 ms` y comprueba que responde `200 OK` antes de cerrar.
11. **`hot_reload_swaps_upstream_seamlessly`:** intercambia `AppState` vía `ArcSwap` en caliente y verifica el cambio inmediato de `v1` a `v2`.
12. **`active_health_check_recovers_backend`:** arranca un backend con `/health` devolviendo `503` (`dprx` devuelve `503`), cambia `/health` a `200` y comprueba la recuperación automática.
13. **`metrics_endpoint_exposes_prometheus_counters`:** valida formato exposición Prometheus en `/metrics`.

## Cómo añadir un nuevo test de integración

Usa el helper `TestProxy::start(toml)` definido en [`tests/integration.rs`](../../tests/integration.rs):

```rust
let up = spawn_echo_upstream("mi-backend").await;
let proxy = TestProxy::start(&format!(r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "main"
targets = [{{ address = "{up}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#)).await;

// Tu petición HTTP contra proxy.addr...

proxy.shutdown().await;
```
