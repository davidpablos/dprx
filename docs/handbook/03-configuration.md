# 03. Referencia de Configuración (`dprx.toml`)

Puedes validar cualquier fichero sin arrancar el servidor:

```bash
dprx --validate -c dprx.toml
```

Ver el ejemplo completo en [`dprx.example.toml`](../../dprx.example.toml).

## `[server]`

| Campo | Tipo | Por defecto | Descripción |
| :--- | :--- | :--- | :--- |
| `listen` | `Vec<SocketAddr>` | *(obligatorio)* | Lista de direcciones IPv4 o IPv6 donde escuchar (p. ej. `["0.0.0.0:8080", "[::]:8080"]`). |
| `workers` | `Option<usize>` | Núcleos CPU | Número de hilos de ejecución (sobrescribible con `--workers`). |
| `runtime` | `string` | `"multi-thread"` | `"multi-thread"` o `"thread-per-core"` (sobrescribible con `--runtime`). |
| `backlog` | `u32` | `4096` | Tamaño de la cola de conexiones TCP pendientes (`listen(backlog)`). |
| `shutdown_timeout_secs` | `u64` | `30` | Tiempo máximo esperando a que drenen las peticiones activas en `SIGTERM`/`SIGINT`. |
| `header_read_timeout_secs` | `u64` | `15` | Tiempo máximo para recibir las cabeceras HTTP de una petición. |
| `metrics_listen` | `Option<SocketAddr>` | `None` | Dirección opcional para exponer `/metrics` (Prometheus) y `/healthz`. |
| `add_forwarded_headers` | `bool` | `true` | Añade `Forwarded` (RFC 7239), `X-Forwarded-*` y `Via: 1.1 dprx`. |

## `[pool]`

| Campo | Tipo | Por defecto | Descripción |
| :--- | :--- | :--- | :--- |
| `idle_timeout_secs` | `u64` | `90` | Tiempo de vida de conexiones keep-alive inactivas hacia el upstream. |
| `max_idle_per_host` | `usize` | `256` | Máximo de conexiones inactivas en pool por backend (por hilo en `thread-per-core`). |
| `connect_timeout_ms` | `u64` | `3000` | Timeout TCP al conectar con el upstream. |
| `request_timeout_ms` | `u64` | `30000` | Timeout esperando las cabeceras de respuesta del upstream (`504`). |

## `[[upstreams]]`

| Campo | Tipo | Por defecto | Descripción |
| :--- | :--- | :--- | :--- |
| `name` | `string` | *(obligatorio)* | Identificador único referenciado desde `[[routes]]`. |
| `algorithm` | `string` | `"round_robin"` | `"round_robin"`, `"weighted_round_robin"` (Nginx SWRR) o `"least_connections"`. |
| `targets` | `array` | *(obligatorio)* | Lista de `{ address = "host:port", weight = 1 }`. |
| `passive_max_fails` | `u32` | `3` | Fallos consecutivos para expulsar temporalmente un target (`0` desactiva). |
| `passive_fail_timeout_secs` | `u64` | `10` | Segundos de cuarentena antes de re-admitir el target (*half-open*). |
| `health_check` | `table` | `None` | Health check activo opcional: `path`, `interval_secs`, `timeout_ms`, `unhealthy_threshold`, `healthy_threshold`. |

## `[[routes]]`

| Campo | Tipo | Por defecto | Descripción |
| :--- | :--- | :--- | :--- |
| `host` | `Option<string>` | `None` | Virtual host opcional (case-insensitive, sin puerto). Si se omite, aplica como ruta global. |
| `path_prefix` | `string` | *(obligatorio)* | Prefijo de ruta que debe empezar por `/`. Respeta fronteras de segmento (`/api` coincide con `/api` y `/api/users`, **no** con `/apiv2`). |
| `upstream` | `string` | *(obligatorio)* | Nombre del upstream destino. |
| `strip_prefix` | `bool` | `false` | Elimina `path_prefix` de la URI antes de reenviar al upstream. |
| `preserve_host` | `bool` | `false` | Mantiene la cabecera `Host` original del cliente en vez de sustituirla por la del backend. |

## Recarga en caliente (`SIGHUP`)

```bash
kill -HUP $(pidof dprx)
```

`dprx` relee, parsea y valida el fichero. Si es válido, intercambia el estado atómicamente con `ArcSwap`. Si hay cualquier error de sintaxis o validación, registra el error en el log y **conserva intacta la configuración anterior**.
