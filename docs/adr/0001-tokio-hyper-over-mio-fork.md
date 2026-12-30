# ADR 0001: Sustituir `mio` + `nix::fork()` por `tokio` + `hyper` 1.x

- **Estado:** Aceptada
- **Fecha:** 2026-12-30

## Contexto

La primera versión de `dprx` (commit `c01071d`) imitaba literalmente el modelo de procesos de Nginx de 2004 usando `mio` (`EPOLLET`), `nix::unistd::fork()` y `socket2::set_reuse_address(true)`.

La auditoría de esa base identificó problemas estructurales severos:
1. **Riesgo de `unsafe { fork() }`:** en C `fork()` aislaba fallos de memoria (segfaults). En Rust (*memory-safe*) no aporta esa ventaja y, en cambio, introduce riesgo real de *deadlocks* si cualquier dependencia ha creado hilos antes del `fork()`.
2. **Thundering herd y fuga de descriptores:** todos los hijos compartían un mismo socket sin `SO_REUSEPORT`, con `listen(128)`, `try_clone()` innecesario y sin `waitpid()` (procesos zombie) ni manejo de señales.
3. **Bugs de protocolo e I/O en `mio`:** lecturas únicas de 512 bytes en modo edge-triggered, `write_all(...).ok()` sobre sockets no bloqueantes, colisión de `Token` tras 1024 conexiones, sin HTTP keep-alive, `println!` síncrono en el *hot path* y múltiples `.unwrap()`.

## Decisión

Demoler por completo `src/process/*` y reconstruir `dprx` sobre:
- **`tokio`** como runtime asíncrono (que internamente usa `mio`).
- **`hyper` 1.x** + **`hyper-util`** para servidor HTTP/1.1 con *keep-alive*, *upgrades* (`101 Switching Protocols`) y pool de clientes upstream.
- **`socket2`** para configuración de listeners IPv4/IPv6 con `SO_REUSEADDR`, `SO_REUSEPORT`, `backlog` configurable (4096 por defecto) y `TCP_NODELAY`.

## Alternativas consideradas

- **Corregir la implementación con `mio`:** obligaría a reimplementar un parser HTTP/1.1 completo (chunked encoding, protección frente a *request smuggling*), backpressure, pools de conexiones, timeouts y DNS asíncrono. Esfuerzo desproporcionado y propenso a vulnerabilidades.
- **Usar `pingora` (Cloudflare):** es un framework de proxy ya resuelto. Ahorra código, pero oculta las piezas fundamentales que `dprx` quiere implementar y entender (routing, load balancing, manejo de headers RFC, hot reload y graceful shutdown).
- **Usar `monoio` / `compio` (`io_uring`):** excelente techo teórico en Linux moderno, pero ecosistema HTTP/1.1 menos maduro que Hyper 1.x y mayor fricción de mantenimiento.

## Consecuencias

- **Positivas:** seguridad de protocolo auditada, HTTP keep-alive y streaming con backpressure real, compatibilidad futura directa con HTTP/2 y TLS (`tokio-rustls`), y código idiomático sin `unsafe`.
- **Negativas:** ligeramente más dependencias en tiempo de compilación frente a `mio` puro; mitigado con un perfil `release` agresivo (`lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = "symbols"`).
