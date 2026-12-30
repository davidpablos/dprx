# 01. Arquitectura de `dprx`

Este capítulo explica cómo se estructura `dprx` por dentro y qué ocurre con cada petición HTTP desde que llega al socket TCP hasta que el último byte vuelve al cliente.

## Flujo de una petición

```mermaid
flowchart LR
    C["Cliente HTTP/1.1"] --> L["TcpListener (socket2: SO_REUSEPORT, backlog 4096, TCP_NODELAY)"]
    L --> S["serve_listener (Hyper 1.x HTTP/1.1)"]
    S --> H["proxy::handle_request"]
    H --> M["Metrics (AtomicU64)"]
    H --> SNAP["ArcSwap<AppState>.load() (lock-free)"]
    SNAP --> R["Router (Host + matchit radix tree)"]
    R --> LB["LoadBalancer (RR / Smooth WRR / Least-Conn)"]
    LB --> HDR["Headers RFC 9110 + RFC 7239"]
    HDR --> CL["ProxyClient (Hyper 1.x Keep-Alive Pool)"]
    CL --> U["Upstream Backend"]
```

1. **Aceptación de conexión (`src/server/mod.rs`):** `socket2` crea el socket soportando IPv4 e IPv6, `SO_REUSEADDR`, `SO_REUSEPORT` y un `backlog` alto (`4096` por defecto). Tras cada `accept()` se activa `TCP_NODELAY` (desactiva Nagle para evitar latencias artificiales de 40 ms en respuestas pequeñas).
2. **Lectura de cabeceras:** `hyper::server::conn::http1::Builder` parsea HTTP/1.1 con `keep_alive(true)`, `pipeline_flush(true)` y `header_read_timeout` (protección básica contra *slowloris*).
3. **Resolución de estado sin locks (`src/config/reload.rs`):** `ctx.state.load()` obtiene una referencia `Arc<AppState>` atómica y *lock-free* al snapshot activo. `ProxyContext` agrupa `state`, `client` y `metrics` en un único `Arc` para minimizar tráfico de contadores de referencias.
4. **Routing (`src/router/mod.rs`):** solo inspecciona la cabecera `Host` (clonando `HeaderValue`, sin allocar `String`) cuando `has_host_routes()` o `add_forwarded_headers` están activos. Busca en el radix tree (`matchit`) del host virtual y cae al router por defecto si no hay coincidencia.
5. **Selección de backend (`src/balancer/`):** `RoundRobin` y `SmoothWeightedRoundRobin` devuelven `Selection::untracked` (cero RMWs atómicos en `active_conns`); `LeastConnections` devuelve `Selection::tracked` (incrementa y decrementa vía RAII `Drop`).
6. **Preparación de URI y cabeceras (`src/proxy/headers.rs`):**
   - Si no hay `strip_prefix`, se clona `PathAndQuery` directamente sin re-parsear la URI.
   - Si es un *upgrade* (`Connection: Upgrade` + `Upgrade`), se captura `hyper::upgrade::on(&mut req)` y se conservan las cabeceras de upgrade.
   - En otro caso, se eliminan todas las cabeceras *hop-by-hop* (RFC 9110 §7.6.1) usando `static HeaderName` pre-validados y evitando reservar `Vec` para `keep-alive`/`close`.
   - Opcionalmente se añaden `Forwarded` (RFC 7239), `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Host` y `Via: 1.1 dprx`.
7. **Forwarding en streaming:** `ctx.client.request(req)` envía el body `hyper::body::Incoming` en streaming hacia el upstream con timeout (`request_timeout_ms`). `Backend::record_success()` usa *read-before-write* para no ensuciar la línea de caché en el camino sano. Si falla -> `502 Bad Gateway`; si expira -> `504 Gateway Timeout`; si no hay backends sanos -> `503 Service Unavailable`.
8. **Respuesta y liberación RAII:**
   - Si el upstream devuelve `101 Switching Protocols`, se lanza `tokio::io::copy_bidirectional` entre cliente y upstream.
   - En una respuesta HTTP normal, el body se envuelve en `TrackedIncoming` dentro de `Either::Left` (cero `Box` en heap). Cuando termina el stream o el cliente corta la conexión, se ejecuta `Drop` sobre `Selection` (decrementando `active_conns` si `tracked == true`).

## Modelos de ejecución (`src/server/runtime.rs`)

| Característica | `multi-thread` (por defecto) | `thread-per-core` |
| :--- | :--- | :--- |
| Runtime Tokio | Un pool *work-stealing* de `N` hilos | `N` runtimes `current_thread` independientes |
| Listeners | Compartidos con `SO_REUSEPORT` | 1 socket `SO_REUSEPORT` por hilo |
| Pool upstream | Compartido entre los `N` hilos | **Thread-local** (cero contención entre núcleos) |
| Mejor para | Cargas mixtas o pocas conexiones largas | Máximo RPS en máquinas multi-core bajo alta concurrencia |

## Mapa de módulos

```text
src/
├── lib.rs                 # Exporta módulos para tests de integración
├── main.rs                # Allocator mimalloc, CLI clap, tracing
├── config/
│   ├── mod.rs             # Esquema TOML y validación semántica
│   └── reload.rs          # AppState inmutable, ArcSwap y SIGHUP
├── metrics/mod.rs         # Contadores atómicos y endpoint /metrics + /healthz
├── balancer/
│   ├── mod.rs             # Backend, ActiveConnGuard (RAII), trait LoadBalancer
│   ├── round_robin.rs     # Round Robin lock-free
│   ├── smooth_wrr.rs      # Nginx Smooth WRR (schedule precomputado lock-free)
│   ├── least_conn.rs      # Least Connections con tie-breaker rotatorio
│   └── health.rs          # Active health checker periódico en background
├── router/mod.rs          # Virtual hosts + matchit radix tree
├── proxy/
│   ├── mod.rs             # Pipeline streaming y TrackedIncoming
│   ├── client.rs          # Pool HTTP/1.1 keep-alive (Hyper 1.x)
│   ├── headers.rs         # RFC 9110 hop-by-hop + RFC 7239 Forwarded
│   ├── upgrade.rs         # WebSockets / HTTP 101 copy_bidirectional
│   └── errors.rs          # Respuestas estáticas 404 / 502 / 503 / 504
└── server/
    ├── mod.rs             # socket2 listener + bucle HTTP/1.1
    ├── runtime.rs         # multi-thread vs thread-per-core
    └── shutdown.rs        # ConnectionTracker + señales SIGTERM/SIGINT
```
