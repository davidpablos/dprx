# 03. Configuration Reference (`dprx.toml`)

You can validate any configuration file without starting the server:

```bash
dprx --validate -c dprx.toml
```

See the full annotated example in [`dprx.example.toml`](../../dprx.example.toml).

## `[server]`

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `listen` | `Vec<SocketAddr>` | `[]` | Plain HTTP IPv4/IPv6 listen addresses (e.g. `["0.0.0.0:8080", "[::]:8080"]`). May be empty if `[tls]` defines listeners. |
| `workers` | `Option<usize>` | CPU cores | Number of worker threads (overridable via `--workers`). |
| `runtime` | `string` | `"multi-thread"` | `"multi-thread"` or `"thread-per-core"` (overridable via `--runtime`). |
| `backlog` | `u32` | `4096` | Pending TCP connection queue size (`listen(backlog)`). |
| `shutdown_timeout_secs` | `u64` | `30` | Maximum time to wait for in-flight requests to drain on `SIGTERM`/`SIGINT`. |
| `header_read_timeout_secs` | `u64` | `15` | Maximum time allowed to complete TLS handshake or receive HTTP request headers. |
| `metrics_listen` | `Option<SocketAddr>` | `None` | Optional listen address exposing Prometheus `/metrics` (with latency histogram) and `/healthz`. |
| `add_forwarded_headers` | `bool` | `true` | Appends `Forwarded` (RFC 7239), `X-Forwarded-*`, and `Via: 1.1 dprx`. |
| `max_connections` | `Option<usize>` | `None` | Optional global cap on concurrent client connections (`Semaphore`). Excess connections are dropped immediately. |
| `max_body_size` | `Option<u64>` | `None` | Optional maximum request body size in bytes (`413 Payload Too Large` on `Content-Length` and streaming chunked bodies). |
| `request_id` | `bool` | `false` | Preserves incoming `X-Request-Id` or generates a 128-bit hex ID, forwards it upstream, and echoes it on the response. |
| `access_log` | `bool` | `false` | Emits structured per-request access logs (`target = "dprx::access"`, `RUST_LOG=info`) with method, path, upstream, status, latency, and `req_id`. |
| `redirect_http_to_https` | `bool` | `false` | Redirects plain HTTP requests to `https://` with `308 Permanent Redirect` (always exempts `/.well-known/acme-challenge/*`). |
| `https_redirect_port` | `Option<u16>` | `None` | Optional non-443 port appended to HTTPS redirect URLs (omit for default port 443). |
| `rate_limit` | `Option<table>` | `None` | Optional global GCRA per-IP rate limiter (`requests_per_second`, `burst`, `max_tracked_ips`, `trust_forwarded_for`). |

## `[compression]` *(optional)*

Disabled by default so plain HTTP benchmarks pay zero compression overhead.

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `enabled` | `bool` | `false` | Enables dynamic streaming compression (`Accept-Encoding` negotiation). |
| `min_size_bytes` | `u64` | `1024` | Skips responses whose known `Content-Length` is below this threshold. |
| `gzip` | `bool` | `true` | Enables `gzip` streaming encoder. |
| `brotli` | `bool` | `true` | Enables `br` (Brotli) streaming encoder. |
| `zstd` | `bool` | `true` | Enables `zstd` streaming encoder (preferred on equal client quality weights). |

## `[tls]` *(optional)*

Omit `[tls]` entirely to run plain HTTP/1.1 with zero TLS overhead. At least one certificate source (`cert_path`/`key_path`, `[[tls.certificates]]`, or `[tls.acme]`) must be configured.

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `listen` | `Vec<SocketAddr>` | *(required if `[tls]` set)* | HTTPS listen addresses (e.g. `["0.0.0.0:8443"]`). |
| `cert_path` | `Option<PathBuf>` | `None` | Optional default fallback PEM certificate chain. Reloaded atomically on `SIGHUP`. |
| `key_path` | `Option<PathBuf>` | `None` | Optional default fallback PEM private key (PKCS#8, RSA, or EC). |
| `certificates` | `Vec<table>` | `[]` | Optional `[[tls.certificates]]` SNI entries: `{ domains = ["api.example.com", "*.example.com"], cert_path, key_path }`. |
| `acme` | `Option<table>` | `None` | Optional `[tls.acme]` automatic Let's Encrypt HTTP-01 manager: `domains`, `email`, `directory_url`, `cache_dir`, `renew_before_days`, `check_interval_secs`. |
| `alpn_protocols` | `Vec<string>` | `["h2", "http/1.1"]` | Advertised ALPN protocols in preference order. |

## `[pool]`

All `[pool]` parameters are hot-reloaded on `SIGHUP` via `ReloadableClient`.

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `idle_timeout_secs` | `u64` | `90` | Lifetime of idle keep-alive connections toward upstreams. |
| `max_idle_per_host` | `usize` | `256` | Maximum idle pooled connections per upstream host (per thread in `thread-per-core`). |
| `connect_timeout_ms` | `u64` | `3000` | Upstream TCP connect timeout. |
| `request_timeout_ms` | `u64` | `30000` | Timeout waiting for upstream response headers (`504`). |
| `read_buffer_bytes` | `Option<usize>` | `Some(65536)` | Exact HTTP/1.1 client read buffer size in bytes (reduces read syscalls for larger responses). |
| `max_retries` | `u32` | `1` | Cross-backend failover retries for idempotent empty-body requests (`GET`/`HEAD`/`OPTIONS`/`PUT`/`DELETE`) on multi-backend upstreams (`0` disables). |

## `[[upstreams]]`

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `name` | `string` | *(required)* | Unique identifier referenced by `[[routes]]`. |
| `algorithm` | `string` | `"round_robin"` | `"round_robin"`, `"weighted_round_robin"` (Nginx SWRR), or `"least_connections"`. |
| `targets` | `array` | *(required)* | List of `{ address = "host:port", weight = 1 }`. |
| `passive_max_fails` | `u32` | `3` | Consecutive failures before temporarily evicting a target (`0` disables). |
| `passive_fail_timeout_secs` | `u64` | `10` | Quarantine seconds before re-admitting the target (half-open recovery). |
| `health_check` | `table` | `None` | Optional active health check: `path`, `interval_secs`, `timeout_ms`, `unhealthy_threshold`, `healthy_threshold`. |

## `[[routes]]`

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `host` | `Option<string>` | `None` | Optional virtual host (case-insensitive, port stripped). Omit for global default routing. |
| `path_prefix` | `string` | *(required)* | Path prefix starting with `/`. Respects segment boundaries (`/api` matches `/api` and `/api/users`, **not** `/apiv2`). |
| `upstream` | `string` | *(required)* | Target upstream name. |
| `strip_prefix` | `bool` | `false` | Strips `path_prefix` from the URI before forwarding upstream. |
| `preserve_host` | `bool` | `false` | Keeps the client's original `Host` header instead of rewriting it to the backend address. |
| `rate_limit` | `Option<table>` | `None` | Optional per-route GCRA per-IP rate limiter (`requests_per_second`, `burst`, `max_tracked_ips`, `trust_forwarded_for`). |

## Hot Reload (`SIGHUP`)

```bash
kill -HUP $(pidof dprx)
```

`dprx` re-reads, parses, and validates the file (including reloading TLS certificate/key PEM files from disk). If valid, it atomically swaps the runtime snapshot via `ArcSwap` — updating routes, upstreams, TLS certificates, request limits, and `[pool]` settings seamlessly. If parsing, validation, or certificate loading fails, it logs the error and **keeps the previous configuration intact**.
