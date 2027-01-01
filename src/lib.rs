#![forbid(unsafe_code)]
//! `dprx` — High-performance HTTP/1.1 & HTTP/2 TLS reverse proxy built on Tokio, Hyper 1.x, and `rustls`.
//!
//! # Architecture overview
//!
//! - [`config`]: TOML schema, semantic validation, and lock-free `SIGHUP` hot reload via `ArcSwap`
//!   (including upstreams, routes, `[pool]`, rate limits, compression, and TLS SNI/ACME certificates).
//! - [`metrics`]: Cache-line-sharded Prometheus counters, per-upstream labeled metrics, latency
//!   histograms, and `/metrics` + `/healthz`.
//! - [`balancer`]: Round Robin, precomputed Nginx Smooth WRR, Least Connections (RAII), and health checks.
//! - [`router`]: Virtual-host + `matchit` radix-tree router respecting segment boundaries.
//! - [`proxy`]: Zero-copy streaming pipeline, GCRA per-IP rate limiting, dynamic streaming compression
//!   (`zstd`/`br`/`gzip`), `LimitedIncoming` body limits, cross-backend idempotent failover retries,
//!   RFC 9110/7239 header handling, `X-Request-Id`, and HTTP `101` upgrades.
//! - [`server`]: `socket2` listener setup, `tokio-rustls` SNI multi-cert TLS termination + HTTP/2 ALPN,
//!   pure-Rust RFC 8555 ACME (Let's Encrypt) HTTP-01 automation, admission control (`max_connections`),
//!   CPU-pinned `thread-per-core` vs `multi-thread` runtimes, and graceful shutdown.

pub mod balancer;
pub mod config;
pub mod metrics;
pub mod proxy;
pub mod router;
pub mod server;
