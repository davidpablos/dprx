# ADR 0002: Pipeline HTTP streaming con `Either<TrackedIncoming, Full<Bytes>>`

- **Estado:** Aceptada
- **Fecha:** 2026-12-30

## Contexto

Un reverse proxy de producción debe reenviar cuerpos de petición y respuesta arbitrariamente grandes (desde 128 B hasta varios GB) sin agotar la RAM y sin añadir asignaciones en el heap por petición en el *hot path*.

En Hyper 1.x, las funciones de servicio suelen devolver `http_body_util::combinators::BoxBody<Bytes, E>`, que introduce una asignación en el heap (`Box::pin`) y *dynamic dispatch* en cada respuesta.

## Decisión

1. **Streaming directo de `hyper::body::Incoming`:** nunca se hace `.collect()` del cuerpo de la petición ni de la respuesta. Hyper propaga *backpressure* de extremo a extremo entre cliente y upstream.
2. **Tipo de cuerpo estático sin `Box`:**
   ```rust
   pub type ProxyBody = Either<TrackedIncoming, Full<Bytes>>;
   ```
   - `Either::Left(TrackedIncoming)` envuelve el stream real del upstream junto con un guardia RAII (`ActiveConnGuard`) sin ninguna asignación en el heap.
   - `Either::Right(Full<Bytes>)` se usa para respuestas sintetizadas localmente (`404`, `502`, `503`, `504`).
3. **`Authority` pre-parseada:** cada `Backend` parsea su `http::uri::Authority` una única vez al cargar la configuración; el *hot path* solo clona un handle barato de `Bytes`.

## Alternativas consideradas

- **Bufferizar cuerpos completos en memoria:** más simple, pero vulnerable a DoS por memoria (`O(tamaño_body)` en vez de `O(1)`).
- **`BoxBody<Bytes, hyper::Error>`:** ergonómico, pero añade una reserva de heap y una vtable por cada respuesta proxificada.

## Consecuencias

- **Positivas:** consumo de memoria `O(1)` por conexión en vuelo, menos presión sobre el allocator y contabilidad exacta de conexiones activas (`least_connections`) hasta que se entrega el último byte del stream.
- **Negativas:** `ProxyBody` requiere mantener un tipo de error uniforme (`hyper::Error`).
