# Architecture Decision Records (ADR)

Este directorio documenta las decisiones arquitectónicas clave de **`dprx`**, el contexto en el que se tomaron, las alternativas descartadas y sus consecuencias técnicas.

## Índice

| ID | Título | Estado | Fecha |
| :--- | :--- | :--- | :--- |
| [0001](0001-tokio-hyper-over-mio-fork.md) | Sustituir `mio` + `nix::fork()` por `tokio` + `hyper` 1.x | Aceptada | 2026-12-30 |
| [0002](0002-streaming-zero-copy-proxy-pipeline.md) | Pipeline HTTP streaming con `Either<TrackedIncoming, Full<Bytes>>` | Aceptada | 2026-12-30 |
| [0003](0003-lock-free-hot-reload-with-arc-swap.md) | Hot reload sin bloqueos mediante `ArcSwap` y `SIGHUP` | Aceptada | 2026-12-30 |
| [0004](0004-load-balancing-swrr-and-raii-least-conn.md) | Smooth WRR precomputado lock-free y Least Connections con RAII `Drop` | Aceptada | 2026-12-30 |
| [0005](0005-multi-thread-vs-thread-per-core-reuseport.md) | Doble modo de ejecución: `multi-thread` vs `thread-per-core` (`SO_REUSEPORT`) | Aceptada | 2026-12-30 |
| [0006](0006-fair-nginx-benchmark-methodology.md) | Metodología de benchmark justo frente a Nginx | Aceptada | 2026-12-30 |
| [0007](0007-hot-path-zero-alloc-and-cache-line-optimization.md) | Optimizaciones del *hot path* (zero-alloc y alineación de línea de caché) | Aceptada | 2026-12-30 |

## Formato

Cada ADR sigue un formato ligero inspirado en MADR / Nygard:
- **Estado**: Propuesta | Aceptada | Reemplazada | Deprecada
- **Contexto**: Qué problema motivó la decisión.
- **Decisión**: Qué arquitectura o herramienta se eligió.
- **Alternativas consideradas**: Por qué se descartaron otras opciones.
- **Consecuencias**: Beneficios, compromisos y riesgos conocidos.
