# 03. Configuration Reference (`dprx.toml`)

You can validate any configuration file without starting the server:

```bash
dprx --validate -c dprx.toml
```

See the full annotated example in [`dprx.example.toml`](../../dprx.example.toml).

## `[server]`

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `listen` | `Vec<SocketAddr>` | *(required)* | List of IPv4 or IPv6 listen addresses (e.g. `["0.0.0.0:8080", "[::]:8080"]`). |
| `workers` | `Option<usize>` | CPU cores | Number of worker threads (overridable via `--workers`). |
| `runtime` | `string` | `"multi-thread"` | `"multi-thread"` or `"thread-per-core"` (overridable via `--runtime`). |
| `backlog` | `u32` | `4096` | Pending TCP connection queue size (`listen(backlog)`). |
| `shutdown_timeout_secs` | `u64` | `30` | Maximum time to wait for in-flight requests to drain on `SIGTERM`/`SIGINT`. |
| `header_read_timeout_secs` | `u64` | `15` | Maximum time allowed to receive HTTP request headers. |
| `metrics_listen` | `Option<SocketAddr>` | `None` | Optional listen address exposing Prometheus `/metrics` and `/healthz`. |
| `add_forwarded_headers` | `bool` | `true` | Appends `Forwarded` (RFC 7239), `X-Forwarded-*`, and `Via: 1.1 dprx`. |

## `[pool]`

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `idle_timeout_secs` | `u64` | `90` | Lifetime of idle keep-alive connections toward upstreams. |
| `max_idle_per_host` | `usize` | `256` | Maximum idle pooled connections per upstream host (per thread in `thread-per-core`). |
| `connect_timeout_ms` | `u64` | `3000` | Upstream TCP connect timeout. |
| `request_timeout_ms` | `u64` | `30000` | Timeout waiting for upstream response headers (`504`). |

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

## Hot Reload (`SIGHUP`)

```bash
kill -HUP $(pidof dprx)
```

`dprx` re-reads, parses, and validates the file. If valid, it atomically swaps the runtime snapshot via `ArcSwap`. If parsing or validation fails, it logs the error and **keeps the previous configuration intact**.
