# ADR 0005: Doble modo de ejecución (`multi-thread` vs `thread-per-core`)

- **Estado:** Aceptada
- **Fecha:** 2026-12-30

## Contexto

Los proxies en Rust suelen usar el scheduler *work-stealing* multi-hilo de Tokio. Aunque es muy equilibrado para cargas heterogéneas, bajo micro-requests sintéticos a muy altos RPS puede existir contención en la cola de tareas y en el pool de conexiones keep-alive compartido entre hilos.

Nginx, en contraste, opera con un modelo *event-loop por proceso* (*shared-nothing*): cada worker acepta sus propias conexiones con `SO_REUSEPORT` y mantiene su propio pool de sockets hacia el upstream sin compartir estado mutable.

## Decisión

Soportar ambos modelos desde el mismo binario mediante `--runtime`:

- **`multi-thread` (por defecto):** un único runtime Tokio multi-hilo con `worker_threads(N)` y un único pool compartido de clientes `hyper-util`. Ideal para cargas heterogéneas y máxima eficiencia de conexiones keep-alive cuando hay pocos clientes por núcleo.
- **`thread-per-core`:** `N` hilos de SO independientes, cada uno con:
  - Su propio runtime `tokio::runtime::Builder::new_current_thread()`.
  - Sus propios sockets de escucha con `SO_REUSEPORT`.
  - Su propio pool `ProxyClient` **thread-local** (cero contención entre núcleos).
  - Lectura lock-free del mismo `Arc<ArcSwap<AppState>>` gestionado por un coordinador ligero de señales y métricas.

## Alternativas consideradas

- **Mantener únicamente `multi-thread`:** habría impedido medir y aprovechar el aislamiento *shared-nothing* frente a Nginx.
- **Mantener únicamente `thread-per-core`:** si un cliente abre pocas conexiones de larga duración o el tráfico está muy desbalanceado, algunos núcleos pueden quedar ociosos mientras otros se saturan.

## Consecuencias

- **Positivas:** permite elegir el modelo óptimo según el tipo de carga y comparar ambos directamente contra Nginx en la suite de benchmarks.
- **Negativas:** en `thread-per-core`, cada hilo mantiene su propio pool upstream, por lo que el límite global máximo de conexiones *idle* hacia un host es `workers * max_idle_per_host`.
