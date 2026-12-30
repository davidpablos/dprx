//! `dprx` — High-performance HTTP/1.1 reverse proxy built on Tokio and Hyper 1.x.
//!
//! # Architecture overview
//!
//! - [`config`]: TOML schema, semantic validation, and lock-free `SIGHUP` hot reload via `ArcSwap`.
//! - [`metrics`]: Cache-line-sharded Prometheus counters and `/metrics` + `/healthz` server.
//! - [`balancer`]: Round Robin, precomputed Nginx Smooth WRR, Least Connections (RAII), and health checks.
//! - [`router`]: Virtual-host + `matchit` radix-tree router respecting segment boundaries.
//! - [`proxy`]: Zero-copy streaming pipeline, RFC 9110/7239 header handling, and HTTP `101` upgrades.
//! - [`server`]: `socket2` listener setup, `multi-thread` vs `thread-per-core` runtimes, and graceful shutdown.

pub mod balancer;
pub mod config;
pub mod metrics;
pub mod proxy;
pub mod router;
pub mod server;
