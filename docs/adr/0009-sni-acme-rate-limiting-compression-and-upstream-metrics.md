# ADR 0009: SNI Multi-Certificate, ACME HTTP-01, GCRA Rate Limiting, Streaming Compression, and Per-Upstream Metrics

- **Status:** Accepted
- **Date:** 2027-01-01

## Context

`dprx` v0.3.0 introduced optional TLS 1.3 / HTTP/2 termination and core production guardrails (`max_connections`, `max_body_size`, failover retries, `X-Request-Id`, and latency histograms). Running multiple real-world services behind a single `dprx` instance requires five additional edge-proxy capabilities without compromising `#![forbid(unsafe_code)]`, `O(1)` streaming memory, or zero-overhead plain-HTTP benchmarks:

1. **Multi-tenant TLS (SNI):** Serving distinct certificates for multiple domains and wildcards (`*.example.com`) on the same HTTPS listener.
2. **Automatic ACME certificates (Let's Encrypt):** Eliminating external `certbot` cron hooks by handling RFC 8555 HTTP-01 challenges, disk persistence, and background renewal natively.
3. **Per-IP rate limiting:** Protecting backends from abusive clients with smooth burst control and bounded memory.
4. **Dynamic streaming compression:** Negotiating `zstd`, `br`, and `gzip` without buffering full upstream payloads or double-compressing binaries.
5. **Per-upstream labeled Prometheus metrics:** Observing traffic, status classes, errors, timeouts, and backend health per upstream pool without adding `HashMap` lookups on the hot path.

## Decision

1. **Lock-free SNI certificate resolution (`src/server/tls.rs`):**
   - Implement `SniCertResolver` (`rustls::server::ResolvesServerCert`) backed by `ArcSwap<CertTable>`.
   - Resolve exact hostnames first, then single-label wildcards (`*.example.com`), then the default fallback certificate (`tls.cert_path`/`tls.key_path` or first configured cert).
   - Both `SIGHUP` static reloads and live ACME renewals atomically publish updated `CertTable` snapshots without dropping active TLS connections.
2. **Pure-Rust RFC 8555 ACME HTTP-01 manager (`src/server/acme.rs`):**
   - Implement a self-contained RFC 8555 v2 client using `aws-lc-rs` (ES256 P-256 JWS signing and RFC 7638 JWK thumbprints), `rcgen` (domain keypair + CSR generation), `x509-parser` (leaf `notAfter` expiry inspection), and `tokio-rustls` + `webpki-roots`.
   - Persist account keys (`0600` on Unix), account metadata, and `<domain>.crt.pem` / `<domain>.key.pem` inside `tls.acme.cache_dir` so restarts immediately load valid certificates.
   - Serve active HTTP-01 tokens directly on HTTP listeners under `/.well-known/acme-challenge/<token>` before routing or optional `redirect_http_to_https` (`308 Permanent Redirect`).
   - Run a background renewal loop bound to `AppState`'s lifecycle channel, renewing certificates within `renew_before_days` and calling `SniCertResolver::upsert_cert(...)` live.
3. **Sharded bounded-memory GCRA IP rate limiting (`src/proxy/rate_limit.rs`):**
   - Implement the Generic Cell Rate Algorithm (single `u64` Theoretical Arrival Time per IP) partitioned across 64 independent mutex shards (`FNV-1a` IP hash).
   - Enforce per-shard capacity caps (`max_tracked_ips / 64`) by evicting expired entries first and oldest entries under flood, bounding RAM strictly.
   - Support optional global `[server.rate_limit]` and per-route `[routes.rate_limit]`, returning `429 Too Many Requests` with `Retry-After` and incrementing `dprx_rate_limited_total`.
4. **Dynamic streaming compression (`src/proxy/compress.rs`):**
   - Replace `Either<TrackedIncoming, Full<Bytes>>` with a 3-variant `ProxyBody` enum (`Stream(TrackedIncoming)`, `Full(Full<Bytes>)`, `Compressed(CompressedBody)`). Uncompressed responses continue to take `ProxyBody::Stream` with zero heap allocation or dynamic dispatch.
   - Negotiate `Accept-Encoding` per RFC 9110 §12.5.3 preferring `zstd` > `br` > `gzip` on equal quality weights.
   - Skip `HEAD`/`1xx`/`204`/`304`, already-encoded responses, `Cache-Control: no-transform`, responses smaller than `min_size_bytes`, and non-compressible MIME types; always set `Vary: Accept-Encoding`, drop `Content-Length`, and weaken strong `ETag`s per RFC 9110 §8.8.3.
   - Stream frames through `async-compression` (`Level::Fastest`) wrapping `TrackedIncoming` so `LeastConnections` RAII guards remain accurate until the final compressed byte is sent.
5. **Zero-lookup sharded per-upstream Prometheus metrics (`src/metrics/mod.rs`):**
   - Attach an `Arc<UpstreamMetrics>` (16 cache-line-aligned `UpstreamMetricShard`s indexed by `THREAD_SHARD`) directly to each `UpstreamEntry` and `CompiledRoute`.
   - Preserve existing `Arc<UpstreamMetrics>` instances across `SIGHUP` reloads in `AppState::from_config_with_prev` so Prometheus counters stay strictly monotonic.
   - Expose `dprx_upstream_requests_total`, `dprx_upstream_responses_total`, `dprx_upstream_pool_errors_total`, `dprx_upstream_pool_timeouts_total`, `dprx_upstream_healthy_backends`, and `dprx_upstream_total_backends` labeled with `upstream="<name>"`.

## Alternatives Considered

- **Third-party ACME wrapper crates (`instant-acme`):** Avoided transitive `hyper`/`rustls` version skew and simplified testing against an in-process mock RFC 8555 server with real HTTP-01 loopback verification.
- **Global `DashMap` or single `Mutex` for IP rate limiting:** A single mutex serializes workers under high RPS; a fixed 64-shard array avoids extra dependencies and guarantees deterministic eviction bounds.
- **Single-map `HashMap<String, Counter>` for per-upstream metrics:** Would require a lock or hash lookup on every request; embedding `Arc<UpstreamMetrics>` directly in `CompiledRoute` reduces the hot path to one L1-local `Relaxed` `fetch_add(1)`.

## Consequences

### Positive
- Single-binary edge proxy capable of multi-domain HTTPS, zero-touch Let's Encrypt issuance/renewal, HTTP→HTTPS redirects, DDoS/abuse throttling, modern `zstd`/`br`/`gzip` streaming compression, and granular Prometheus observability.
- `#![forbid(unsafe_code)]` preserved across the entire crate.
- All new features are opt-in: when `[tls]`, `[compression]`, and `rate_limit` are omitted, the plain-HTTP hot path remains allocation-free and benchmark-compatible.

### Trade-offs
- HTTP-01 ACME validation cannot issue wildcard (`*.example.com`) certificates (DNS-01 would be required for automated wildcards; static `[[tls.certificates]]` supports wildcards today).
- Adding `async-compression` (`zstd`/`brotli`/`gzip`) and `x509-parser` increases release binary size slightly (~1.5 MB).
