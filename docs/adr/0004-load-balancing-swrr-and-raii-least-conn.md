# ADR 0004: Smooth WRR precomputado lock-free y Least Connections con RAII `Drop`

- **Estado:** Aceptada
- **Fecha:** 2026-12-30

## Contexto

El balanceo de carga ponderado ingenuo (enviar `w` peticiones seguidas al mismo backend antes de cambiar) genera ráfagas de tráfico perjudiciales. Por otro lado, un algoritmo `least_connections` que decrementa manualmente el contador tras recibir la respuesta pierde la cuenta cuando un cliente cancela la petición a mitad de camino (*panic*, timeout o desconexión TCP).

## Decisión

1. **Smooth Weighted Round Robin (algoritmo exacto de Nginx):**
   - Cuando la suma de pesos es `<= 4096`, se precomputa al arrancar el ciclo exacto periódico de SWRR en un `Vec<usize>` (p. ej. para `(5, 1, 1)` produce `[A, A, B, A, C, A, A]`).
   - En estado sano, seleccionar backend es **totalmente lock-free**: un único `AtomicUsize::fetch_add(1, Ordering::Relaxed)` indexa la tabla precomputada.
   - Si el backend seleccionado está marcado como *unhealthy* (o la suma de pesos supera `4096`), se cae automáticamente al algoritmo SWRR dinámico protegido por un `Mutex` sobre los backends sanos.
2. **Least Connections con guardia RAII (`ActiveConnGuard`):**
   - Al seleccionar un backend, `ActiveConnGuard::acquire()` incrementa `active_conns`.
   - El guardia viaja dentro de `TrackedIncoming` (para respuestas en streaming) o dentro de la tarea del túnel `101 Upgrade`.
   - `impl Drop for ActiveConnGuard` decrementa `active_conns` pase lo que pase, incluso si Tokio cancela el *future* por desconexión del cliente.
3. **Health checks híbridos:**
   - *Pasivos:* `passive_max_fails` fallos consecutivos expulsan al backend durante `passive_fail_timeout_secs`, tras lo cual vuelve en modo *half-open*.
   - *Activos:* tarea periódica en background que evalúa un endpoint HTTP (`/health`) con umbrales de subida y bajada configurables.

## Alternativas consideradas

- **SWRR dinámico siempre bajo `Mutex`:** introduce contención entre hilos en cada petición incluso cuando todos los backends están sanos.
- **Contadores manuales para `least_connections`:** propensos a fugas silenciosas en rutas de error o cancelación asíncrona.

## Consecuencias

- **Positivas:** distribución idéntica a Nginx con coste `O(1)` lock-free en el camino feliz y cero fugas en contadores de conexiones activas.
- **Negativas:** si un upstream tiene pesos gigantescos cuya suma excede `4096`, usa la ruta dinámica con `Mutex`.
