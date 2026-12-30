# 02. Conceptos de Rust aplicados en `dprx`

Si vienes de otro lenguaje (o estás aprendiendo Rust), esta guía mapea cada patrón real de `dprx` con el problema de rendimiento o seguridad que resuelve.

## 1. `async/await` y tareas ligeras (Tokio)

A diferencia de crear un hilo de SO por conexión, `tokio::spawn` lanza una tarea (*green thread*) de pocos cientos de bytes. Cuando una conexión espera datos de red (`read`/`write`), la tarea cede el hilo al runtime para que atienda otras miles de conexiones.

- Dónde verlo: [`src/server/mod.rs`](../../src/server/mod.rs) y [`src/proxy/upgrade.rs`](../../src/proxy/upgrade.rs).

## 2. `Arc<T>` y los traits `Send + Sync`

`Arc` (*Atomic Reference Counted*) permite compartir datos inmutables entre hilos de forma segura y sin copias. El compilador solo permite cruzar hilos si el tipo implementa `Send` (puede moverse a otro hilo) y `Sync` (puede compartirse por referencia `&T`).

- Dónde verlo: `Arc<Metrics>`, `Arc<Backend>`, `Arc<dyn LoadBalancer>`.

## 3. Patrón RAII y el trait `Drop`

En Rust no hace falta recordar `finally { decrement(); }`. Cuando un valor sale de ámbito (por retorno normal, error `?` o cancelación de un *future* asíncrono), Rust ejecuta automáticamente su método `Drop::drop`.

En `dprx` lo usamos en tres sitios clave:
1. **`Selection` (`src/balancer/mod.rs`):** en modo `tracked` (`LeastConnections`), incrementa `active_conns` al elegir backend y lo decrementa siempre al terminar el streaming o el túnel WebSocket.
2. **`ActiveConnectionGuard` (`src/metrics/mod.rs`):** mantiene el gauge `dprx_active_connections` exacto.
3. **`impl Drop for AppState` (`src/config/reload.rs`):** cuando una recarga `SIGHUP` reemplaza la configuración antigua y termina la última petición en vuelo de ese snapshot, automáticamente avisa a los *health checkers* antiguos que se detengan.

## 4. `ArcSwap` vs `RwLock`

Un `RwLock` obliga a cada lector a modificar un contador compartido de lectores; en 4–16 núcleos a cientos de miles de RPS, esa línea de caché rebota constantemente entre CPUs (*cache-line bouncing*). `ArcSwap<AppState>` permite leer el snapshot actual con una operación casi gratuita y publicar una nueva configuración atómicamente con `.store(...)`.

- Dónde verlo: [`src/config/reload.rs`](../../src/config/reload.rs) y [ADR 0003](../adr/0003-lock-free-hot-reload-with-arc-swap.md).

## 5. Enums de cero asignación (`Either` en lugar de `BoxBody`)

`Box<dyn Body>` reserva memoria en el heap y llama a través de una vtable en cada chunk de respuesta. Usar `http_body_util::Either<TrackedIncoming, Full<Bytes>>` resuelve el tipo en tiempo de compilación (*static dispatch*) y evita reservas innecesarias.

- Dónde verlo: [`src/proxy/mod.rs`](../../src/proxy/mod.rs).

## 6. Atómicos con `Ordering::Relaxed`, *sharding* y *read-before-write*

Para contadores de métricas o cursores de `RoundRobin` no necesitamos sincronizar otras variables alrededor del contador. `Ordering::Relaxed` garantiza atomicidad sin añadir barreras de memoria costosas entre núcleos.

Además, `dprx` aplica dos trucos de arquitectura de CPUs modernas (ver [ADR 0007](../adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md)):
- **Alineación a línea de caché (`#[repr(align(64))]`) y *sharding* (`Metrics`):** cada hilo incrementa su propio shard en caché L1 sin invalidar las cachés de otros núcleos.
- **Read-before-write (`Backend::record_success`):** comprobar `load() != 0` antes de hacer `store(0)` evita tráfico MESI innecesario cuando todo va bien.

## 7. Manejo de errores sin `.unwrap()` en producción

- `thiserror` (`ConfigError`) define errores tipados para la librería.
- `anyhow::Result` añade contexto humano (`.with_context(...)`) en el arranque y recarga.
- En el *hot path* de red jamás se llama a `.unwrap()` ni `.expect()`: cualquier fallo de red se traduce en `502`, `503` o `504`.
