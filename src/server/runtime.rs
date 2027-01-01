//! Runtime execution models: Tokio `multi-thread` vs CPU-pinned shared-nothing `thread-per-core`.
//!
//! - **`multi-thread`:** one Tokio work-stealing runtime sharing a single reloadable upstream pool.
//! - **`thread-per-core`:** `N` independent OS threads pinned to distinct allowed CPU cores
//!   (respecting `taskset` affinity), each running a `current_thread` Tokio runtime, its own
//!   `SO_REUSEPORT` HTTP/HTTPS listeners, and a thread-local reloadable upstream pool.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use tokio::sync::{Semaphore, watch};
use tracing::{debug, error, info};

use crate::config::reload::{AppState, SharedState, spawn_sighup_reloader};
use crate::config::{Config, RuntimeMode};
use crate::metrics::{Metrics, spawn_metrics_server};
use crate::proxy::client::ReloadableClient;
use crate::server::{ServeParams, bind_tcp_listener, serve_listener, serve_tls_listener, shutdown};

pub fn run(cfg: Config, config_path: PathBuf) -> Result<()> {
    match cfg.server.runtime {
        RuntimeMode::MultiThread => run_multi_thread(cfg, config_path),
        RuntimeMode::ThreadPerCore => run_thread_per_core(cfg, config_path),
    }
}

fn run_multi_thread(cfg: Config, config_path: PathBuf) -> Result<()> {
    let workers = cfg.effective_workers();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .thread_name("dprx-mt")
        .build()
        .context("failed to build Tokio multi-thread runtime")?;

    rt.block_on(async move {
        let metrics = Metrics::with_latency_histogram(cfg.server.metrics_listen.is_some());
        let initial_state = AppState::from_config_with_metrics(&cfg, Arc::clone(&metrics))?;
        let pool_gen = initial_state.pool_generation;
        let state: SharedState = Arc::new(ArcSwap::from_pointee(initial_state));
        let client = ReloadableClient::new(&cfg.pool, pool_gen);
        let conn_limiter = cfg
            .server
            .max_connections
            .map(|limit| Arc::new(Semaphore::new(limit)));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let reload_handle = spawn_sighup_reloader(
            config_path,
            Arc::clone(&state),
            Arc::clone(&metrics),
            shutdown_rx.clone(),
        );

        let metrics_handle = cfg.server.metrics_listen.map(|addr| {
            spawn_metrics_server(
                addr,
                Arc::clone(&metrics),
                Some(Arc::clone(&state)),
                shutdown_rx.clone(),
            )
        });

        let mut server_handles = Vec::with_capacity(cfg.total_listeners());
        for addr in &cfg.server.listen {
            let listener = bind_tcp_listener(*addr, cfg.server.backlog, true)
                .with_context(|| format!("failed to bind HTTP {addr}"))?;
            info!(addr = %addr, proto = "http", mode = "multi-thread", workers, "listening");

            let params = ServeParams {
                state: Arc::clone(&state),
                client: Arc::clone(&client),
                metrics: Arc::clone(&metrics),
                header_read_timeout: cfg.header_read_timeout(),
                shutdown_timeout: cfg.shutdown_timeout(),
                conn_limiter: conn_limiter.clone(),
            };
            server_handles.push(tokio::spawn(serve_listener(
                listener,
                params,
                shutdown_rx.clone(),
            )));
        }

        if let Some(tls_cfg) = &cfg.tls {
            for addr in &tls_cfg.listen {
                let listener = bind_tcp_listener(*addr, cfg.server.backlog, true)
                    .with_context(|| format!("failed to bind HTTPS {addr}"))?;
                info!(
                    addr = %addr,
                    proto = "https",
                    alpn = ?tls_cfg.alpn_protocols,
                    mode = "multi-thread",
                    workers,
                    "listening"
                );

                let params = ServeParams {
                    state: Arc::clone(&state),
                    client: Arc::clone(&client),
                    metrics: Arc::clone(&metrics),
                    header_read_timeout: cfg.header_read_timeout(),
                    shutdown_timeout: cfg.shutdown_timeout(),
                    conn_limiter: conn_limiter.clone(),
                };
                server_handles.push(tokio::spawn(serve_tls_listener(
                    listener,
                    params,
                    shutdown_rx.clone(),
                )));
            }
        }

        shutdown::wait_for_shutdown_signal().await;
        info!("shutdown signal received, draining connections");
        let _ = shutdown_tx.send(true);

        for handle in server_handles {
            let _ = handle.await;
        }
        let _ = reload_handle.await;
        if let Some(mh) = metrics_handle {
            let _ = mh.await;
        }

        info!("dprx shut down cleanly");
        Ok(())
    })
}

fn run_thread_per_core(cfg: Config, config_path: PathBuf) -> Result<()> {
    let workers = cfg.effective_workers();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let metrics = Metrics::with_latency_histogram(cfg.server.metrics_listen.is_some());
    let conn_limiter = cfg
        .server
        .max_connections
        .map(|limit| Arc::new(Semaphore::new(limit)));

    // Query currently allowed CPU cores (respects `taskset` / cgroup cpuset).
    let allowed_cores = core_affinity::get_core_ids().unwrap_or_default();

    // Coordinator runtime owns AppState (and active health checks), signal handling,
    // SIGHUP reloads, and optional Prometheus metrics endpoint.
    let coord_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to build coordinator runtime")?;

    let (state, initial_pool_gen): (SharedState, u64) = coord_rt.block_on(async {
        let initial_state = AppState::from_config_with_metrics(&cfg, Arc::clone(&metrics))?;
        let pool_gen = initial_state.pool_generation;
        Ok::<_, anyhow::Error>((Arc::new(ArcSwap::from_pointee(initial_state)), pool_gen))
    })?;

    let mut worker_handles = Vec::with_capacity(workers);
    for worker_id in 0..workers {
        let state = Arc::clone(&state);
        let metrics = Arc::clone(&metrics);
        let conn_limiter = conn_limiter.clone();
        let shutdown_rx = shutdown_rx.clone();
        let cfg = cfg.clone();
        let pinned_core = if allowed_cores.is_empty() {
            None
        } else {
            Some(allowed_cores[worker_id % allowed_cores.len()])
        };

        let handle = thread::Builder::new()
            .name(format!("dprx-core-{worker_id}"))
            .spawn(move || {
                if let Some(core_id) = pinned_core {
                    let ok = core_affinity::set_for_current(core_id);
                    debug!(worker_id, core = core_id.id, pinned = ok, "worker CPU affinity");
                }

                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        error!(worker_id, error = %e, "failed to create worker runtime");
                        return;
                    }
                };

                rt.block_on(async move {
                    // Thread-local reloadable connection pool avoids cross-core mutex contention.
                    let client = ReloadableClient::new(&cfg.pool, initial_pool_gen);
                    let mut listener_tasks = Vec::with_capacity(cfg.total_listeners());

                    for addr in &cfg.server.listen {
                        let listener = match bind_tcp_listener(*addr, cfg.server.backlog, true) {
                            Ok(l) => l,
                            Err(e) => {
                                error!(worker_id, addr = %addr, error = %e, "failed to bind SO_REUSEPORT HTTP listener");
                                return;
                            }
                        };
                        if worker_id == 0 {
                            info!(addr = %addr, proto = "http", mode = "thread-per-core", workers, "listening");
                        }
                        let params = ServeParams {
                            state: Arc::clone(&state),
                            client: Arc::clone(&client),
                            metrics: Arc::clone(&metrics),
                            header_read_timeout: cfg.header_read_timeout(),
                            shutdown_timeout: cfg.shutdown_timeout(),
                            conn_limiter: conn_limiter.clone(),
                        };
                        listener_tasks.push(tokio::spawn(serve_listener(
                            listener,
                            params,
                            shutdown_rx.clone(),
                        )));
                    }

                    if let Some(tls_cfg) = &cfg.tls {
                        for addr in &tls_cfg.listen {
                            let listener = match bind_tcp_listener(*addr, cfg.server.backlog, true) {
                                Ok(l) => l,
                                Err(e) => {
                                    error!(worker_id, addr = %addr, error = %e, "failed to bind SO_REUSEPORT HTTPS listener");
                                    return;
                                }
                            };
                            if worker_id == 0 {
                                info!(
                                    addr = %addr,
                                    proto = "https",
                                    alpn = ?tls_cfg.alpn_protocols,
                                    mode = "thread-per-core",
                                    workers,
                                    "listening"
                                );
                            }
                            let params = ServeParams {
                                state: Arc::clone(&state),
                                client: Arc::clone(&client),
                                metrics: Arc::clone(&metrics),
                                header_read_timeout: cfg.header_read_timeout(),
                                shutdown_timeout: cfg.shutdown_timeout(),
                                conn_limiter: conn_limiter.clone(),
                            };
                            listener_tasks.push(tokio::spawn(serve_tls_listener(
                                listener,
                                params,
                                shutdown_rx.clone(),
                            )));
                        }
                    }

                    for task in listener_tasks {
                        let _ = task.await;
                    }
                });
            })
            .with_context(|| format!("failed to spawn worker thread {worker_id}"))?;

        worker_handles.push(handle);
    }

    coord_rt.block_on(async move {
        let reload_handle = spawn_sighup_reloader(
            config_path,
            Arc::clone(&state),
            Arc::clone(&metrics),
            shutdown_rx.clone(),
        );
        let metrics_handle = cfg.server.metrics_listen.map(|addr| {
            spawn_metrics_server(
                addr,
                Arc::clone(&metrics),
                Some(Arc::clone(&state)),
                shutdown_rx.clone(),
            )
        });

        shutdown::wait_for_shutdown_signal().await;
        info!("shutdown signal received, draining all worker threads");
        let _ = shutdown_tx.send(true);

        let _ = reload_handle.await;
        if let Some(mh) = metrics_handle {
            let _ = mh.await;
        }
    });

    for handle in worker_handles {
        let _ = handle.join();
    }

    info!("dprx shut down cleanly");
    Ok(())
}
