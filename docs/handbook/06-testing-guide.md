# 06. Testing Guide (Unit and Integration)

The `dprx` test suite is designed to be **fast, deterministic, and self-contained**: it requires no Docker, Nginx, or fixed ports. Every integration test spins up its own `dprx` instance and ephemeral upstreams on `127.0.0.1:0` (kernel-assigned ports).

## Running the Tests

```bash
# Full suite (unit + integration)
cargo test --workspace

# Library unit tests only
cargo test --lib

# A single integration test with visible output
cargo test --test integration least_connections_routes_around_slow_backend -- --nocapture

# Interactive documentation generated from Rustdoc comments
cargo doc --no-deps --open
```

## Unit Tests Map (18 tests)

| Module | Test | What It Guarantees |
| :--- | :--- | :--- |
| `config::mod` | `valid_minimal_config_parses_and_validates` | Default values and minimal TOML parsing. |
| `config::mod` | `unknown_upstream_reference_fails` | Routes cannot reference non-existent upstreams. |
| `config::mod` | `zero_weight_fails_validation` | Rejects weight `0` on targets. |
| `config::mod` | `invalid_authority_fails_validation` | Rejects full URLs with scheme/path in `target.address`. |
| `config::mod` | `duplicate_route_fails_validation` | Normalizes host (case-insensitive) and trailing `/` before duplicate detection. |
| `metrics::mod` | `sharded_metrics_aggregate_accurately_across_threads` | 8 threads increment concurrently and `aggregate()` sums to exactly `4000` with no lost updates. |
| `balancer::mod` | `tracked_selection_decrements_on_drop_and_untracked_does_not` | `Selection::untracked` never touches `active_conns`; `Selection::tracked` increments and returns to `0` on drop. |
| `balancer::mod` | `passive_failure_ejects_and_recovers` | Evicts after `max_fails` consecutive failures and re-admits (half-open) after timeout. |
| `balancer::round_robin` | `cycles_evenly_and_skips_unhealthy` | Uniform circular sequence and immediate skipping of unhealthy nodes. |
| `balancer::smooth_wrr` | `matches_exact_nginx_swrr_sequence` | Verifies exact Nginx sequence for `(5, 1, 1)` → `[A, A, B, A, C, A, A]`. |
| `balancer::smooth_wrr` | `dynamic_fallback_preserves_weights_when_backend_down` | When a node goes down, dynamic fallback preserves the `20:10` ratio between weights `2:1`. |
| `balancer::least_conn` | `picks_least_loaded_backend_and_recovers_on_drop` | Routes to the least-loaded backend and re-balances as soon as the RAII guard drops. |
| `router::mod` | `respects_prefix_boundaries_and_host_routing` | Case-insensitive port-stripped virtual hosts and segment boundaries (`/api` ≠ `/apiv2`). |
| `router::mod` | `strip_port_handles_ipv4_domain_and_ipv6` | Strips `:port` on domains, IPv4, and IPv6 `[::1]:8080` without allocating. |
| `proxy::mod` | `builds_upstream_uri_with_and_without_strip_prefix` | Preserves query strings and normalizes `/v1?a=1` → `/?a=1` when stripping prefix. |
| `proxy::headers` | `strips_standard_and_connection_nominated_headers` | Strips RFC 9110 headers and custom headers nominated in `Connection`. |
| `proxy::headers` | `preserves_upgrade_headers_when_upgrading` | Keeps `Connection: Upgrade` and `Upgrade` when an upgrade is active. |
| `proxy::headers` | `appends_forwarded_and_x_forwarded_for` | Appends client IP to `X-Forwarded-For`, emits `Forwarded` (RFC 7239) and `Via: 1.1 dprx`. |

## End-to-End Integration Tests (`tests/integration.rs`, 13 tests)

1. **`forwards_get_and_large_streaming_post`:** verifies regular `GET` and a **4 MB** `POST` payload byte-for-byte.
2. **`reuses_keep_alive_connection`:** sends 5 sequential requests over a single TCP socket confirming real keep-alive reuse.
3. **`routes_by_host_prefix_strip_and_404`:** validates virtual host with port (`API.LOCAL:8080` → `api.local`), `strip_prefix = true`, default route, and `404 Not Found`.
4. **`strips_hop_by_hop_and_adds_forwarded_headers`:** verifies the exact headers received by a real upstream server.
5. **`weighted_round_robin_distributes_according_to_weights`:** 80 requests across weights `(5, 2, 1)` → exactly `50`, `20`, and `10`.
6. **`least_connections_routes_around_slow_backend`:** occupies a slow backend (`200 ms`) and sends 6 requests against an idle fast peer; confirms the fast backend absorbs the traffic and `active_conns` returns to `0`.
7. **`passive_failover_and_504_timeout_and_503_all_down`:** triggers `502` on a closed port, verifies passive eviction, failover to healthy peer, and `503` when the sole backend is down.
8. **`gateway_timeout_returns_504`:** backend slower than `request_timeout_ms` returns `504 Gateway Timeout`.
9. **`http_101_upgrade_tunnels_bidirectionally`:** negotiates `HTTP/1.1 101 Switching Protocols` and verifies raw bidirectional byte echo.
10. **`graceful_shutdown_completes_in_flight_request`:** triggers shutdown mid-request (`250 ms`) and asserts it finishes with `200 OK` before exit.
11. **`hot_reload_swaps_upstream_seamlessly`:** atomically swaps `AppState` via `ArcSwap` and verifies immediate cutover from `v1` to `v2`.
12. **`active_health_check_recovers_backend`:** starts a backend returning `503` on `/health` (`dprx` returns `503`), flips `/health` to `200`, and confirms automatic recovery.
13. **`metrics_endpoint_exposes_prometheus_counters`:** validates Prometheus exposition output on `/metrics`.

## Writing a New Integration Test

Use the `TestProxy::start(toml)` helper in [`tests/integration.rs`](../../tests/integration.rs):

```rust
let up = spawn_echo_upstream("my-backend").await;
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

// Issue HTTP requests against proxy.addr...

proxy.shutdown().await;
```
