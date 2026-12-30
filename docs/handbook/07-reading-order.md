# 07. Orden de lectura recomendado (para estudiar `dprx`)

Si estás aprendiendo Rust y programación de red, **no empieces leyendo `src/server/runtime.rs`**. Sigue este orden progresivo de menor a mayor complejidad; cada paso introduce 1 o 2 conceptos concretos que ya están comentados en el propio código (`//!` y `///`).

---

## Etapa 1 — Los cimientos (tipos, errores y configuración)

1. **[`src/lib.rs`](../../src/lib.rs)** *(1 min)* — Mapa general del crate y por qué existe `lib.rs` además de `main.rs`.
2. **[`src/proxy/errors.rs`](../../src/proxy/errors.rs)** *(2 min)* — Cómo construir respuestas HTTP estáticas sin reservar memoria en el heap.
3. **[`src/config/mod.rs`](../../src/config/mod.rs)** *(10 min)* — `serde`, valores por defecto en TOML, errores tipados con `thiserror` y validación semántica antes de abrir sockets.
   - *Fíjate en:* `Config::validate()` y `normalize_prefix()`.

## Etapa 2 — Estructuras lock-free y concurrencia

4. **[`src/metrics/mod.rs`](../../src/metrics/mod.rs)** *(10 min)* — **Sharding alineado a línea de caché (`#[repr(align(64))]`)** + `thread_local!` + guardia RAII `ActiveConnectionGuard`.
   - *Pregunta para reflexionar:* ¿Por qué usamos `Ordering::Relaxed` en vez de `Ordering::SeqCst` para contadores?
5. **[`src/balancer/mod.rs`](../../src/balancer/mod.rs)** *(15 min)* — `BackendState` separado de metadatos inmutables, **read-before-write** en `record_success()`, trait `LoadBalancer: Send + Sync`, y `Selection::tracked` vs `Selection::untracked`.
   - *Fíjate en:* `impl Drop for Selection`.
6. **[`src/balancer/round_robin.rs`](../../src/balancer/round_robin.rs)** *(5 min)* — El balanceador más simple: `AtomicUsize::fetch_add` + `wrapping_add`.
7. **[`src/balancer/least_conn.rs`](../../src/balancer/least_conn.rs)** *(5 min)* — Selección por mínimo + cursor `tie_breaker` para evitar *herding* sobre el índice `0`.
8. **[`src/balancer/smooth_wrr.rs`](../../src/balancer/smooth_wrr.rs)** *(10 min)* — Precomputación del ciclo exacto de Nginx SWRR para ir lock-free en el camino feliz + fallback dinámico bajo `Mutex`.

## Etapa 3 — Routing y protocolo HTTP

9. **[`src/router/mod.rs`](../../src/router/mod.rs)** *(10 min)* — `matchit` radix tree, sintaxis `/{*rest}`, fronteras de segmento y `strip_port` zero-alloc (incluyendo IPv6).
10. **[`src/proxy/headers.rs`](../../src/proxy/headers.rs)** *(10 min)* — RFC 9110 §7.6.1 (*hop-by-hop*), `HeaderName` estáticos, `fast-skip` para evitar `Vec` en `Connection`, y RFC 7239 `Forwarded`.
11. **[`src/proxy/client.rs`](../../src/proxy/client.rs)** *(5 min)* — Configuración del pool keep-alive en Hyper 1.x (y la trampa del `TokioTimer` obligatorio).
12. **[`src/proxy/upgrade.rs`](../../src/proxy/upgrade.rs)** *(5 min)* — Detección de `Connection: Upgrade` y puente TCP bidireccional con `tokio::io::copy_bidirectional`.
13. **[`src/proxy/mod.rs`](../../src/proxy/mod.rs)** *(15 min)* — **El corazón del proxy.** `ProxyContext`, `ProxyBody = Either<TrackedIncoming, Full<Bytes>>`, `TrackedIncoming` (`impl Body`), y `handle_request()` de principio a fin.

## Etapa 4 — Runtime, señales y ciclo de vida

14. **[`src/config/reload.rs`](../../src/config/reload.rs)** *(10 min)* — Snapshots inmutables con `ArcSwap`, parada automática de *health checks* en `Drop` y señal `SIGHUP`.
15. **[`src/balancer/health.rs`](../../src/balancer/health.rs)** *(8 min)* — Tarea en background con `tokio::select!` y `watch::Receiver<bool>`.
16. **[`src/server/shutdown.rs`](../../src/server/shutdown.rs)** *(8 min)* — `ConnectionTracker` (por qué no usamos `GracefulShutdown` de `hyper-util` directamente con `UpgradeableConnection`) y señales `SIGINT`/`SIGTERM`.
17. **[`src/server/mod.rs`](../../src/server/mod.rs)** *(10 min)* — `socket2` (`SO_REUSEADDR`, `SO_REUSEPORT`, `backlog`, `TCP_NODELAY`) y bucle `accept()` con `http1::Builder::serve_connection(...).with_upgrades()`.
18. **[`src/server/runtime.rs`](../../src/server/runtime.rs)** *(10 min)* — Comparación directa lado a lado entre `run_multi_thread` y `run_thread_per_core`.
19. **[`src/main.rs`](../../src/main.rs)** *(3 min)* — Allocator `mimalloc`, CLI con `clap` y `tracing_subscriber`.

## Etapa 5 — Validación y rendimiento

20. **[`tests/integration.rs`](../../tests/integration.rs)** — Cómo testear sistemas asíncronos de red de forma fiable con Tokio.
21. **[`benches/upstream/src/main.rs`](../../benches/upstream/src/main.rs)** y **[`benches/loadgen/src/main.rs`](../../benches/loadgen/src/main.rs)** — Cómo diseñar un banco de pruebas sintético con histograma log-lineal de microsegundos sin ordenar millones de muestras.

---

### Truco extra para estudiar

Ejecuta:
```bash
cargo doc --no-deps --open
```
Y navega el árbol de módulos en tu navegador con enlaces cruzados entre tipos, traits y explicaciones.
