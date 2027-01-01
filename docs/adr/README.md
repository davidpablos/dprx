# Architecture Decision Records (ADR)

This directory documents the key architectural decisions behind **`dprx`**, the context in which they were made, the alternatives considered, and their technical trade-offs.

## Index

| ID | Title | Status | Date |
| :--- | :--- | :--- | :--- |
| [0001](0001-tokio-hyper-over-mio-fork.md) | Replace `mio` + `nix::fork()` with `tokio` + `hyper` 1.x | Accepted | 2026-12-30 |
| [0002](0002-streaming-zero-copy-proxy-pipeline.md) | Streaming HTTP Pipeline with `Either<TrackedIncoming, Full<Bytes>>` | Accepted | 2026-12-30 |
| [0003](0003-lock-free-hot-reload-with-arc-swap.md) | Lock-Free Hot Reload with `ArcSwap` and `SIGHUP` | Accepted | 2026-12-30 |
| [0004](0004-load-balancing-swrr-and-raii-least-conn.md) | Precomputed Lock-Free Smooth WRR and RAII Least Connections | Accepted | 2026-12-30 |
| [0005](0005-multi-thread-vs-thread-per-core-reuseport.md) | Dual Runtime Mode: `multi-thread` vs `thread-per-core` (`SO_REUSEPORT`) | Accepted | 2026-12-30 |
| [0006](0006-fair-nginx-benchmark-methodology.md) | Fair Nginx Benchmark Methodology | Accepted | 2026-12-30 |
| [0007](0007-hot-path-zero-alloc-and-cache-line-optimization.md) | Hot-Path Optimizations (Zero-Alloc and Cache-Line Alignment) | Accepted | 2026-12-30 |
| [0008](0008-tls-http2-and-production-hardening.md) | TLS Termination, HTTP/2 ALPN, and Production Hardening | Accepted | 2026-12-30 |
| [0009](0009-sni-acme-rate-limiting-compression-and-upstream-metrics.md) | SNI Multi-Certificate, ACME HTTP-01, GCRA Rate Limiting, Streaming Compression, and Per-Upstream Metrics | Accepted | 2027-01-01 |

## Format

Each ADR follows a lightweight MADR / Nygard structure:
- **Status**: Proposed | Accepted | Superseded | Deprecated
- **Context**: What problem motivated the decision.
- **Decision**: What architecture or tool was chosen.
- **Alternatives Considered**: Why other options were rejected.
- **Consequences**: Benefits, trade-offs, and known risks.
