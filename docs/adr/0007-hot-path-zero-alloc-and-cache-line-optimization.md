# ADR 0007: Optimizaciones del *hot path* (zero-alloc y alineación de línea de caché)

- **Estado:** Aceptada
- **Fecha:** 2026-12-30

## Contexto

El primer benchmark de `dprx` v0.2.0 frente a `nginx:stable` (registrado en `benches/results/baseline-v0.2.0.md`) ya mostró un rendimiento sólido (`195.7%` de Nginx en streaming `64 KB`, `110%` en `Connection: close`, `79–86%` en micro-payloads `128 B` y `75–81%` en load balancing `lb-swrr-c256`).

La auditoría del *hot path* reveló varias fricciones evitables en sistemas multi-core a >200k req/s:
1. **False sharing en `Metrics`:** todos los workers incrementaban los mismos `AtomicU64` en una única línea de caché.
2. **Escrituras atómicas innecesarias en `Backend::record_success()`:** cada petición sana ejecutaba dos `store(0)` sobre la misma línea de caché que `healthy` y `active_conns`, invalidando la caché L1 de los demás núcleos (tráfico MESI).
3. **Overhead de `active_conns` en algoritmos que no lo necesitan:** `RoundRobin` y `SmoothWeightedRoundRobin` hacían `fetch_add(1)` y `fetch_sub(1)` en cada petición aunque nunca leen `active_conns`.
4. **Asignaciones evitables por petición:**
   - `host_header.map(str::to_owned)` asignaba un `String` en cada petición incluso sin virtual hosts ni cabeceras `Forwarded`.
   - `build_upstream_uri` re-parseaba `PathAndQuery` aunque `strip_prefix == false`.
   - `strip_hop_by_hop` creaba un `Vec<HeaderName>` y usaba `&str` sin pre-validar.
   - `serve_listener` clonaba 3 `Arc` separados (`state`, `client`, `metrics`) en vez de 1.
   - `prepare_upstream_request_headers` validaba `HeaderValue::from_str(&backend.address)` en cada petición.

## Decisión

Aplicar las siguientes optimizaciones limpias y sin `unsafe`:

1. **`Metrics` shardeado en 16 slots alineados a 64 bytes (`#[repr(align(64))]`)** con índice `thread_local!`. La suma se hace solo al leer `/metrics`.
2. **`BackendState` alineado a 64 bytes + `read-before-write` en `record_success()`:** comprobar `load() != 0` antes de llamar a `store(0)`. Además se pre-calcula `Backend::host_header: HeaderValue`.
3. **`Selection` unificado con tracking opcional:** un único `Arc<Backend>` y `tracked: bool`. `RoundRobin` y `SmoothWeightedRoundRobin` usan `Selection::untracked`; `LeastConnections` usa `Selection::tracked` (RAII `Drop`).
4. **Eliminación de allocaciones en el *hot path*:**
   - `Router::has_host_routes()` evita clonar `Host` cuando no hace falta (y si hace falta, se clona `HeaderValue` con refcount, nunca `String`).
   - `build_upstream_uri` clona `PathAndQuery` directamente sin re-parsear cuando `!strip_prefix || prefix == "/"`.
   - `strip_hop_by_hop` usa `static HeaderName` pre-validados y omite `keep-alive`/`close` para evitar crear el `Vec`.
   - `ProxyContext` agrupa `state`, `client` y `metrics` bajo un único `Arc`.

## Consecuencias

- **Positivas:** menos contención de líneas de caché, menos tráfico atómico y menos presión sobre el allocator manteniendo el código legible e idiomático (cero `unsafe`).
- **Negativas:** `Metrics` ocupa ligeramente más memoria (~1 KB en lugar de ~72 bytes) y sumar `/metrics` recorre 16 shards (despreciable en cold path).

## Impacto medido (Antes vs Después)

Datos medidos en el mismo entorno (16 cores, `proxy=0-3`, `loadgen=4-7`, `upstream=8-11`, `10s` + `2s` warmup, `0` errores; fuente: [`baseline-v0.2.0.md`](../../benches/results/baseline-v0.2.0.md) vs [`latest.md`](../../benches/results/latest.md)):

| Escenario | `dprx-mt` Antes | `dprx-mt` Después | Delta req/s | `p99` Antes → Después |
| :--- | ---: | ---: | ---: | ---: |
| `small-c64` | 210,927 | **219,579** | **+4.1%** | 0.478 → **0.461 ms** |
| `small-c256` | 220,267 | **229,319** | **+4.1%** | 1.849 → **1.776 ms** |
| `64k-c128` | 62,686 | **63,344** | **+1.0%** | 3.385 → 3.398 ms |
| `close-c128` | 95,800 | **99,384** | **+3.7%** | 1.303 → **1.293 ms** |
| **`lb-swrr-c256`** | 181,590 | **223,686** | **+23.2%** | 2.230 → **1.824 ms (-18.2%)** |

La mayor ganancia (`+23.2%` en `lb-swrr-c256`) provino de eliminar las escrituras atómicas innecesarias en `active_conns` (`Selection::untracked` para SWRR/RR) y en `Backend::record_success()` (*read-before-write*), que antes provocaban intensa invalidación de líneas de caché entre los 4 núcleos al repartir tráfico entre 3 upstreams.
