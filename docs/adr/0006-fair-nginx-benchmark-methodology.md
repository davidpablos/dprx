# ADR 0006: Metodología de benchmark justo frente a Nginx

- **Estado:** Aceptada
- **Fecha:** 2026-12-30

## Contexto

Muchos benchmarks públicos entre proxies nuevos y Nginx están sesgados por configuraciones por defecto incompatibles:
1. Nginx habla **HTTP/1.0 sin keep-alive** con el upstream si no se especifica lo contrario, lo que castiga injustamente a Nginx frente a un proxy HTTP/1.1 moderno.
2. Las imágenes `nginx:alpine` usan `musl` (cuyo allocator y pila estándar difieren de `glibc`), distorsionando comparativas frente a binarios compilados sobre `glibc`.
3. Ejecutar proxy, generador de carga y upstream en los mismos núcleos CPU genera contención artificial y falsas latencias `p99`.
4. Las redes *bridge* de Docker (`veth` + NAT/iptables) saturan el kernel antes que el proxy.

## Decisión

La suite en `benches/` aplica estas reglas estrictas de paridad (*apples-to-apples*):

1. **Upstream keep-alive explícito en Nginx:** `proxy_http_version 1.1;`, `proxy_set_header Connection "";`, `proxy_buffering off;` y `keepalive 256;`.
2. **Mismo nivel de logging y headers:** `access_log off;` en Nginx; `RUST_LOG=error` y `add_forwarded_headers = false` en `benches/dprx.toml`.
3. **Aislamiento de CPUs con `taskset` / `--cpuset-cpus`:**
   - `0-3`: proxy bajo prueba (`worker_processes 4` / `--workers 4`).
   - `4-7`: generador de carga (`benches/loadgen`, histograma exacto de microsegundos).
   - `8-11`: upstreams sintéticos en Rust (`benches/upstream`, respuestas estáticas desde RAM).
4. **Entorno de red nativo:** si no hay `nginx` nativo en el host, se utiliza `docker run --network host --ulimit nofile=65535:65535 nginx:stable` (Debian/`glibc`, nunca `alpine`/`musl`).
5. **Cinco escenarios reproducibles:** micro-payload `128 B` keep-alive (`c=64` y `c=256`), streaming `64 KB` (`c=128`), conexiones efímeras `Connection: close` (`c=128`) y load balancing Smooth WRR con 3 upstreams (`c=256`).

## Consecuencias

- **Positivas:** resultados reproducibles con un solo comando (`./benches/run_bench.sh`), comparables y defendibles técnicamente sin trucos de configuración.
- **Negativas:** los resultados miden fundamentalmente coste de proxy HTTP/1.1 en loopback; para escenarios TLS o HTTP/2 deberán añadirse benchmarks específicos en el futuro.
