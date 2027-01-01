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

## Unit Tests Map (28 tests)

| Module | Test | What It Guarantees |
| :--- | :--- | :--- |
| `config::mod` | `valid_minimal_config_parses_and_validates` | Default values and minimal TOML parsing. |
| `config::mod` | `unknown_upstream_reference_fails` | Routes cannot reference non-existent upstreams. |
| `config::mod` | `zero_weight_fails_validation` | Rejects weight `0` on targets. |
| `config::mod` | `invalid_authority_fails_validation` | Rejects full URLs with scheme/path in `target.address`. |
| `config::mod` | `duplicate_route_fails_validation` | Normalizes host (case-insensitive) and trailing `/` before duplicate detection. |
| `config::mod` | `invalid_limits_and_missing_tls_files_fail_validation` | Rejects `max_connections = 0`, `max_body_size = 0`, and missing TLS PEM paths at validation time. |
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
| `proxy::headers` | `appends_forwarded_and_x_forwarded_for_with_https_proto` | Appends client IP to `X-Forwarded-For`, emits `Forwarded` (RFC 7239) with `proto=https`, and adds `Via: 1.1 dprx`. |
| `proxy::headers` | `request_id_preserves_existing_or_generates_hex` | Generates 32-char hex `X-Request-Id` when absent and preserves existing values. |
| `proxy::rate_limit` | `gcra_allows_burst_denies_excess_and_recovers` | Verifies exact GCRA burst allowance, `429` `Retry-After`, refill recovery, and per-IP isolation. |
| `proxy::rate_limit` | `extracts_forwarded_ip_only_when_trusted` | Uses socket IP by default and honors `X-Forwarded-For` only when `trust_forwarded_for = true`. |
| `proxy::compress` | `negotiates_encoding_with_quality_weights` | Verifies RFC 9110 `Accept-Encoding` quality parsing (`zstd` > `br` > `gzip` tie-breaking, `q=0` exclusion). |
| `proxy::compress` | `filters_mime_size_and_existing_encoding` | Skips `HEAD`, tiny responses, already-encoded bodies, and non-compressible MIME types like `image/png`. |
| `proxy::compress` | `weakens_strong_etag_and_sets_vary` | Sets `Content-Encoding`, strips `Content-Length`, weakens strong `ETag` (`W/"..."`), and merges `Vary: Accept-Encoding`. |
| `server::tls` | `sni_resolver_matches_exact_wildcard_and_default` | Verifies exact-over-wildcard SNI precedence, single-label `*.example.com`, and fallback default cert. |
| `server::acme` | `extracts_x509_not_after_and_detects_renewal` | Parses leaf X.509 `notAfter` timestamp and evaluates renewal window against cached PEM files. |
| `server::acme` | `challenge_store_inserts_reads_and_removes` | Verifies concurrent HTTP-01 token lifecycle in `AcmeChallengeStore`. |

## End-to-End Integration Tests (`tests/integration.rs`, 25 tests)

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
14. **`tls_http1_and_http2_alpn_with_https_forwarded_headers`:** generates an ephemeral self-signed certificate with `rcgen`, verifies HTTPS/1.1 (`X-Forwarded-Proto: https`) and multiplexed HTTP/2 (`ALPN: h2`) over a single TLS connection.
15. **`tls_certificate_hot_reload_via_arc_swap`:** rotates PEM cert/key on disk and swaps `AppState` via `ArcSwap`, verifying subsequent TLS handshakes immediately serve the new certificate.
16. **`max_connections_rejects_excess_connections`:** enforces `max_connections = 1`, confirms excess TCP connections are dropped and counted in `rejected_connections_total`, and verifies permit release after completion.
17. **`max_body_size_rejects_oversized_requests_with_413`:** verifies `200 OK` within limit, fast-path `413` via `Content-Length`, and streaming `413` on oversized `Transfer-Encoding: chunked` uploads.
18. **`request_id_preserves_and_generates_header`:** confirms 32-char hex `X-Request-Id` generation/echo and verbatim preservation of client-supplied IDs.
19. **`idempotent_failover_retry_masks_dead_backend`:** verifies transparent retry onto a healthy peer when a dead backend is still in rotation (`200 OK` + `retries_total` incremented).
20. **`metrics_exposes_latency_histogram_when_enabled`:** confirms `dprx_request_duration_seconds_bucket` and `_count` populate accurately when latency sampling is active.
21. **`sni_multi_certificate_resolves_exact_wildcard_and_default`:** configures 3 distinct certs (`default`, `api.example.com`, `*.example.com`) and verifies TLS handshakes receive the exact matching certificate per SNI hostname.
22. **`rate_limiting_enforces_429_with_retry_after_globally_and_per_route`:** verifies per-route and global GCRA bursts return `429 Too Many Requests` with `Retry-After` and increment `dprx_rate_limited_total`.
23. **`dynamic_streaming_compression_zstd_brotli_gzip_and_skips_binary`:** validates `zstd`, `br`, and `gzip` negotiation with byte-for-byte decompression, ETag weakening, `Vary: Accept-Encoding`, and skipping of `image/png` and tiny bodies.
24. **`acme_http01_end_to_end_issues_and_serves_live_tls_cert`:** spins up a mock RFC 8555 ACME v2 CA that performs a real HTTP-01 loopback check against `dprx`, signs a CSR, verifies disk caching, `308` HTTP→HTTPS redirect, and live CA-verified HTTPS proxying.
25. **`per_upstream_prometheus_metrics_and_preservation_across_reload`:** scrapes `/metrics` for labeled per-upstream counters and backend health gauges, performs an `ArcSwap` hot reload, and confirms counters remain strictly monotonic.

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
