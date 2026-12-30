# ADR 0003: Hot reload sin bloqueos mediante `ArcSwap` y `SIGHUP`

- **Estado:** Aceptada
- **Fecha:** 2026-12-30

## Contexto

Un reverse proxy debe permitir cambiar rutas, upstreams o pesos sin tirar conexiones activas ni reiniciar el proceso. Si la tabla de routing y los balanceadores se protegen con `std::sync::RwLock` o `tokio::sync::RwLock`, **cada petición entrante** toca el contador atómico de lectura de un mismo lock global, provocando *cache-line bouncing* entre núcleos en sistemas multi-core.

## Decisión

Encapsular la configuración ejecutable (`Router`, balanceadores, `request_timeout`, `add_forwarded_headers` y canal de parada de *health checks*) en un snapshot inmutable `AppState`, publicado en un `Arc<ArcSwap<AppState>>`:

1. **Lectura en el *hot path*:** `let snapshot = state.load();` — sin locks, sin contención de escritura y sin riesgo de *writer starvation*.
2. **Recarga atómica en `SIGHUP`:**
   - Leer y parsear el nuevo `dprx.toml`.
   - Ejecutar `Config::validate()`. Si falla, se loguea el error y el snapshot anterior permanece intacto.
   - Construir el nuevo `AppState` (incluyendo sus tareas de *health check* activo).
   - Ejecutar `state.store(Arc::new(new_state))`.
3. **Limpieza automática en `Drop`:** cuando las últimas peticiones en vuelo sueltan su referencia al `AppState` antiguo, su `impl Drop` envía señal `true` por `watch::Sender<bool>` para detener limpiamente los *health checkers* obsoletos.

## Alternativas consideradas

- **`RwLock<AppState>`:** contención medible en líneas de caché a altos RPS (>100k req/s) en múltiples núcleos.
- **Reinicio de proceso con paso de sockets (`SCM_RIGHTS`):** excelente para actualizar el binario, pero innecesariamente complejo solo para recargar configuración.

## Consecuencias

- **Positivas:** recargas atómicas con impacto cero en latencia p99, imposibilidad de estados inconsistentes a mitad de recarga y liberación limpia de tareas de fondo.
- **Negativas:** durante el instante de la recarga coexisten en RAM el snapshot antiguo y el nuevo (insignificante para configuraciones de proxy).
