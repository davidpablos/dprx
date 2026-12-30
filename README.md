# dprx

Reverse proxy HTTP/1.1 de alto rendimiento escrito en Rust sobre **Tokio** y **Hyper 1.x**, reconstruido desde cero tras demoler el prototipo original en `mio` + `fork()`.

## Características principales

- **Pipeline streaming zero-copy:** reenvía peticiones y respuestas en streaming (`hyper::body::Incoming`) con *backpressure* real y consumo de memoria `O(1)` (`Either<TrackedIncoming, Full<Bytes>>`, sin `BoxBody` en el *hot path*).
- **Doble modelo de ejecución:**
  - `multi-thread` (Tokio *work-stealing*, pool upstream compartido).
  - `thread-per-core` (1 runtime `current_thread` por núcleo, `SO_REUSEPORT` y pool upstream *thread-local*).
- **Cumplimiento HTTP:** Keep-Alive end-to-end, eliminación de cabeceras *hop-by-hop* (RFC 9110 §7.6.1), `Forwarded` (RFC 7239), `X-Forwarded-*`, `Via` y túneles bidireccionales para **WebSockets / `101 Switching Protocols`**.
- **Routing rápido:** virtual hosts (`Host` header) + árbol radix (`matchit`) con respeto de fronteras de segmento y `strip_prefix` opcional.
- **Load Balancing y resiliencia:**
  - Round Robin lock-free.
  - **Smooth Weighted Round Robin (Nginx SWRR)** con tabla periódica precomputada lock-free.
  - **Least Connections** con guardia RAII (`Drop`) acoplado al ciclo de vida del stream.
  - Health checks **pasivos** (expulsión temporal y recuperación *half-open*) y **activos** periódicos en background.
- **Operación en producción:**
  - *Graceful shutdown* ante `SIGTERM`/`SIGINT` con timeout configurable.
  - *Hot reload* atómico y *lock-free* ante `SIGHUP` (`ArcSwap`).
  - Endpoint Prometheus `/metrics` y `/healthz`.
  - Allocator `mimalloc` activado por defecto (`--no-default-features` para compararlo con el allocator del sistema).

## Arquitectura

```mermaid
flowchart LR
    C["Clientes HTTP/1.1"] --> L["TCP Listeners (SO_REUSEPORT, backlog 4096, TCP_NODELAY)"]
    L --> T["Tokio (multi-thread / thread-per-core)"]
    T --> H["Hyper 1.x Streaming"]
    H --> R["Router (Host + matchit)"]
    R --> B["Balancer (RR / Smooth WRR / Least-Conn RAII)"]
    B --> P["Hyper Keep-Alive Pool"]
    P --> U["Upstreams"]
    CFG["dprx.toml + SIGHUP"] -. "ArcSwap (lock-free)" .-> R
    HC["Active Health Checks"] -. "AtomicBool" .-> B
```

## Inicio rápido

```bash
# Compilar en modo release (LTO fat, codegen-units=1, panic=abort)
cargo build --release --workspace

# Validar configuración
./target/release/dprx --validate -c dprx.example.toml

# Arrancar en modo multi-thread (por defecto)
./target/release/dprx -c dprx.example.toml

# Arrancar en modo thread-per-core con 4 workers
./target/release/dprx -c dprx.example.toml --runtime thread-per-core --workers 4

# Recargar configuración en caliente
kill -HUP $(pidof dprx)
```

## Tests y calidad

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Benchmarks vs Nginx y `rxh` (Antonio Sarosi)

Medición real en 16 cores (CPU pinning: `0-3` proxy con 4 workers, `4-7` `dprx-loadgen`, `8-11` upstreams sintéticos en Rust; `nginx:stable` Debian/`glibc` con `--network host`, `access_log off`, `proxy_http_version 1.1`, `keepalive 256`, `proxy_buffering off`; `rxh` compilado desde `antoniosarosi/rxh` en *release*; duración `10s` + `2s` warmup, **`0` errores en las 20 ejecuciones**):

| Escenario | `dprx-mt` | `dprx-tpc` | `nginx:stable` | `rxh` | `dprx-mt` vs Nginx | `dprx-mt` vs `rxh` |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `small-c64` (128 B KA) | 219,579 | 214,675 | 251,252 | 16,612 | **87.4%** | **13.2×** |
| `small-c256` (128 B KA) | 229,319 | 208,749 | 253,177 | 16,251 | **90.6%** | **14.1×** |
| `64k-c128` (64 KB stream) | **63,344** (3.96 GB/s) | 53,512 (3.34 GB/s) | 31,474 (1.97 GB/s) | 3,086 (193 MB/s) | **201.3% (2×)** | **20.5×** |
| `close-c128` (`Connection: close`) | **99,384** | 84,516 | 86,473 | 53,708 | **114.9%** | **1.85×** |
| `lb-swrr-c256` (3 upstreams SWRR) | 223,686 | 198,706 | 235,408 | 25,212 | **95.0%** | **8.9×** |

Tabla completa con latencias `p50`/`p95`/`p99`/`p99.9`, RSS, comparativa **Antes vs Después** de [ADR 0007](docs/adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md) y análisis técnico de `rxh` en [05. Benchmarking comparativo frente a Nginx y `rxh`](docs/handbook/05-benchmarking.md).

```bash
# Ejecutar los 4 proxies (usa INCLUDE_RXH=0 para omitir rxh)
./benches/run_bench.sh
```

## Documentación

### Handbook
- [01. Arquitectura](docs/handbook/01-architecture.md)
- [02. Conceptos de Rust aplicados en `dprx`](docs/handbook/02-rust-concepts.md)
- [03. Referencia de configuración (`dprx.toml`)](docs/handbook/03-configuration.md)
- [04. Operaciones, señales y tuning en Linux](docs/handbook/04-operations.md)
- [05. Benchmarking comparativo frente a Nginx y `rxh`](docs/handbook/05-benchmarking.md)
- [06. Guía de pruebas (unitarias e integración)](docs/handbook/06-testing-guide.md)
- [07. Orden de lectura recomendado (para estudiar `dprx`)](docs/handbook/07-reading-order.md)

### Architecture Decision Records (ADR)
- [Índice de ADRs](docs/adr/README.md)
  - [ADR 0001: Sustituir `mio` + `nix::fork()` por `tokio` + `hyper` 1.x](docs/adr/0001-tokio-hyper-over-mio-fork.md)
  - [ADR 0002: Pipeline HTTP streaming con `Either<TrackedIncoming, Full<Bytes>>`](docs/adr/0002-streaming-zero-copy-proxy-pipeline.md)
  - [ADR 0003: Hot reload sin bloqueos mediante `ArcSwap` y `SIGHUP`](docs/adr/0003-lock-free-hot-reload-with-arc-swap.md)
  - [ADR 0004: Smooth WRR precomputado lock-free y Least Connections con RAII `Drop`](docs/adr/0004-load-balancing-swrr-and-raii-least-conn.md)
  - [ADR 0005: Doble modo de ejecución (`multi-thread` vs `thread-per-core`)](docs/adr/0005-multi-thread-vs-thread-per-core-reuseport.md)
  - [ADR 0006: Metodología de benchmark justo frente a Nginx](docs/adr/0006-fair-nginx-benchmark-methodology.md)
  - [ADR 0007: Optimizaciones del *hot path* (zero-alloc y alineación de línea de caché)](docs/adr/0007-hot-path-zero-alloc-and-cache-line-optimization.md)

## Licencia

MIT — ver [LICENSE](LICENSE).
