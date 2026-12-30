# 05. Benchmarking comparativo frente a Nginx y `rxh`

## Objetivo

Comparar **`dprx` (multi-thread)**, **`dprx` (thread-per-core)**, **Nginx (`nginx:stable`)** y **`rxh` (Antonio Sarosi)** de forma reproducible, honesta y sin sesgos de configuración.

## Cómo ejecutarlo

```bash
cargo build --release --workspace
./benches/run_bench.sh
```

Variables opcionales:
- `DURATION=30` (por defecto `15` segundos por escenario)
- `WARMUP=5` (por defecto `3` segundos)
- `WORKERS=4` (por defecto `4`)
- `INCLUDE_RXH=0` (por defecto `1`: clona y compila `antoniosarosi/rxh` en `benches/.cache/rxh`, ignorado por Git, quitando únicamente las dos `#![feature(...)]` ya estabilizadas en Rust 1.70/1.76)
- `PROXY_CPUS=0-3 LOADGEN_CPUS=4-7 UPSTREAM_CPUS=8-11`

El script:
1. Lanza 3 instancias de `benches/upstream` (respuestas estáticas pre-asignadas en RAM) fijadas en `UPSTREAM_CPUS`.
2. Arranca cada proxy en `PROXY_CPUS` (detecta `nginx` nativo; si no está instalado, usa `docker run --network host --cpuset-cpus=... nginx:stable` sobre Debian/`glibc`).
3. Ejecuta los 5 escenarios con `benches/loadgen` (histograma log-lineal de microsegundos) fijado en `LOADGEN_CPUS`.
4. Guarda la tabla Markdown en `benches/results/latest.md`.

## Trampas evitadas (ver [ADR 0006](../adr/0006-fair-nginx-benchmark-methodology.md))

- **Nginx HTTP/1.0 upstream:** en `benches/nginx.conf` activamos explícitamente `proxy_http_version 1.1;`, `proxy_set_header Connection "";`, `proxy_buffering off;` y `keepalive 256;`.
- **`nginx:alpine` (`musl`):** usamos `nginx:stable` (Debian/`glibc`) para igualdad de runtime.
- **Contención de CPU:** proxy, generador y upstream corren en núcleos disjuntos.
- **Red bridge de Docker:** se usa exclusivamente `--network host`.

## Escenarios

| Escenario | Descripción | Qué evalúa |
| :--- | :--- | :--- |
| `small-c64` | `128 B`, Keep-Alive, 64 conexiones | Latencia base y overhead del event loop |
| `small-c256` | `128 B`, Keep-Alive, 256 conexiones | Escalado y contención del pool upstream |
| `64k-c128` | `64 KB`, Keep-Alive, 128 conexiones | Eficiencia de streaming y backpressure |
| `close-c128` | `128 B`, `Connection: close`, 128 conexiones | Coste de `accept()`, `SO_REUSEPORT` y teardown TCP |
| `lb-swrr-c256` | `128 B`, 3 upstreams SWRR `(5, 2, 1)`, 256 conexiones | Coste del balanceador y pools múltiples |

## Resultados medidos (4 proxies, `0` errores en las 20 ejecuciones)

Entorno de ejecución:
- Host Linux x86_64 (16 cores), `rustc 1.101.0`, `ulimit -n 524288`.
- `dprx` release: `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `mimalloc` (binario stripped de `3.2 MB`).
- `nginx:stable` (Debian/`glibc`) con `--network host`, `--cpuset-cpus="0-3"`, `--ulimit nofile=65535:65535`.
- `rxh` (`antoniosarosi/rxh`, `cargo build --release`, `stdout` redirigido a `/dev/null`).
- Aislamiento CPU: `proxy=0-3`, `loadgen=4-7`, `upstream=8-11`.
- Duración: `10s` por escenario (`2s` warmup), `4` workers.

| Escenario | Proxy | req/s | MB/s | p50 (ms) | p95 (ms) | p99 (ms) | p99.9 (ms) | Errors | RSS |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `small-c64` | `dprx-mt` | 219,579 | 26.8 | 0.288 | 0.401 | 0.461 | 0.659 | 0 | 21.2MB |
| `small-c256` | `dprx-mt` | 229,319 | 28.0 | 1.112 | 1.557 | 1.776 | 2.037 | 0 | 33.6MB |
| `64k-c128` | `dprx-mt` | 63,344 | 3,959.0 | 1.999 | 2.910 | 3.398 | 4.040 | 0 | 68.4MB |
| `close-c128` | `dprx-mt` | 99,384 | 12.1 | 0.669 | 1.061 | 1.293 | 1.821 | 0 | 30.5MB |
| `lb-swrr-c256` | `dprx-mt` | 223,686 | 27.3 | 1.141 | 1.584 | 1.824 | 2.250 | 0 | 36.7MB |
| `small-c64` | `dprx-tpc` | 214,675 | 26.2 | 0.301 | 0.369 | 0.386 | 0.449 | 0 | 22.6MB |
| `small-c256` | `dprx-tpc` | 208,749 | 25.5 | 1.183 | 1.508 | 1.976 | 2.472 | 0 | 38.4MB |
| `64k-c128` | `dprx-tpc` | 53,512 | 3,344.5 | 2.183 | 4.043 | 4.573 | 5.092 | 0 | 79.2MB |
| `close-c128` | `dprx-tpc` | 84,516 | 10.3 | 0.796 | 1.400 | 1.894 | 4.307 | 0 | 47.3MB |
| `lb-swrr-c256` | `dprx-tpc` | 198,706 | 24.3 | 1.291 | 1.654 | 2.013 | 3.344 | 0 | 43.5MB |
| `small-c64` | `nginx` | 251,252 | 30.7 | 0.248 | 0.283 | 0.729 | 0.904 | 0 | 13.27MiB |
| `small-c256` | `nginx` | 253,177 | 30.9 | 1.016 | 1.134 | 1.288 | 1.978 | 0 | 15.46MiB |
| `64k-c128` | `nginx` | 31,474 | 1,967.2 | 4.003 | 4.816 | 5.266 | 5.569 | 0 | 15.87MiB |
| `close-c128` | `nginx` | 86,473 | 10.6 | 0.754 | 1.206 | 1.486 | 2.740 | 0 | 15.55MiB |
| `lb-swrr-c256` | `nginx` | 235,408 | 28.7 | 1.014 | 1.330 | 1.738 | 2.335 | 0 | 17.14MiB |
| `small-c64` | `rxh` | 16,612 | 2.0 | 0.925 | 20.850 | 25.600 | 31.070 | 0 | 6.5MB |
| `small-c256` | `rxh` | 16,251 | 2.0 | 4.500 | 78.900 | 102.000 | 126.000 | 0 | 11.9MB |
| `64k-c128` | `rxh` | 3,086 | 192.9 | 41.150 | 43.030 | 44.200 | 46.350 | 0 | 12.0MB |
| `close-c128` | `rxh` | 53,708 | 6.6 | 2.207 | 3.174 | 3.658 | 4.286 | 0 | 11.9MB |
| `lb-swrr-c256` | `rxh` | 25,212 | 3.1 | 4.082 | 55.900 | 76.010 | 94.300 | 0 | 13.8MB |

## Antes vs Después de las optimizaciones (`ADR 0007`)

Comparación directa de `dprx-mt` entre [`benches/results/baseline-v0.2.0.md`](../../benches/results/baseline-v0.2.0.md) y la versión optimizada:

| Escenario | Baseline `dprx-mt` | Optimizado `dprx-mt` | Mejora req/s | `p99` Antes → Después |
| :--- | ---: | ---: | ---: | ---: |
| `small-c64` | 210,927 | **219,579** | **+4.1%** | 0.478 → **0.461 ms** |
| `small-c256` | 220,267 | **229,319** | **+4.1%** | 1.849 → **1.776 ms** |
| `64k-c128` | 62,686 | **63,344** | **+1.0%** | 3.385 → 3.398 ms |
| `close-c128` | 95,800 | **99,384** | **+3.7%** | 1.303 → **1.293 ms** |
| **`lb-swrr-c256`** | 181,590 | **223,686** | **+23.2%** | 2.230 → **1.824 ms (-18.2%)** |

## Lectura técnica y lecciones de arquitectura

1. **`dprx` vs `nginx:stable`:**
   - **Streaming `64k-c128`:** `dprx-mt` alcanza **3.96 GB/s (63,344 req/s)** frente a **1.97 GB/s (31,474 req/s)** de Nginx (**2.01× más rápido**, p99 `3.40 ms` vs `5.27 ms`). Nota honesta: Nginx corrió con `proxy_buffering off;` para igualar el modo streaming sin buffer.
   - **Conexiones efímeras `close-c128`:** `dprx-mt` supera a Nginx en un **+14.9%** (`99,384` vs `86,473` req/s) y con menor latencia p99 (`1.29 ms` vs `1.49 ms`).
   - **Micro-payloads Keep-Alive y Load Balancing:** `dprx-mt` alcanza el **87.4%** (`small-c64`), **90.6%** (`small-c256`) y **95.0%** (`lb-swrr-c256`) del throughput de Nginx.
   - **Latencia de cola en `small-c64`:** `dprx-tpc` logró mejor `p99` (`0.386 ms`) y `p99.9` (`0.449 ms`) que Nginx (`0.729 ms` y `0.904 ms`).
2. **Por qué `rxh` rinde ~16k req/s (y por qué es una lección de oro):**
   - Nuestra suite reproduce casi al milímetro los **~15,000 req/s** que Antonio Sarosi mostró en su vídeo (`16,612 req/s` en `small-c64`).
   - **Sin pool keep-alive hacia el upstream:** `rxh/src/service/proxy.rs` ejecuta `TcpStream::connect(to)` + `handshake` por cada petición, pagando el coste completo de 3-way handshake y teardown en cada request.
   - **Sin `TCP_NODELAY`:** en `64k-c128`, `rxh` presenta un `p50` de **`41.15 ms`**, la firma exacta del algoritmo de **Nagle + delayed ACK (40 ms)** en Linux.
   - **Logging obligatorio por petición en `stdout`:** `rxh` imprime una línea por cada request sin flag para silenciarlo (aunque `run_bench.sh` redirige `stdout` a `/dev/null`, sigue ejecutando la syscall `write(1, ...)` y tomando el lock global de `stdout`).
   - **Extras por petición:** inyecta `Forwarded` siempre (en este benchmark `dprx` y `nginx` lo desactivan para paridad) y envuelve cada respuesta en `BoxBody`.
3. **Memoria (RSS):** Nginx y `rxh` consumen menos RAM (`13–17 MiB` y `6.5–13.8 MB` respectivamente) frente a `dprx` (`21–79 MB`), que incluye las arenas pre-reservadas de `mimalloc` y los buffers de streaming para alta concurrencia.
