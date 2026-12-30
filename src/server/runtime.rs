//! Runtime execution models: Tokio `multi-thread` vs shared-nothing `thread-per-core`.
//!
//! - **`multi-thread`:** one Tokio work-stealing runtime sharing a single upstream pool.
//! - **`thread-per-core`:** `N` independent OS threads, each running a `current_thread`
//!   Tokio runtime, its own `SO_REUSEPORT` listener, and a thread-local upstream pool
//!   to eliminate cross-core contention.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use tokio::sync::watch;
use tracing::{error, info};

use crate::config::reload::{AppState, SharedState, spawn_sighup_reloader};
use crate::config::{Config, RuntimeMode};
use crate::metrics::{Metrics, spawn_metrics_server};
use crate::proxy::client::build_client;
use crate::server::{ServeParams, bind_tcp_listener, serve_listener, shutdown};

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
        let initial_state = AppState::from_config(&cfg)?;
        let state: SharedState = Arc::new(ArcSwap::from_pointee(initial_state));
        let metrics = Metrics::new();
        let client = build_client(&cfg.pool);

        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let reload_handle = spawn_sighup_reloader(
            config_path,
            Arc::clone(&state),
            Arc::clone(&metrics),
            shutdown_rx.clone(),
        );

        let metrics_handle = cfg
            .server
            .metrics_listen
            .map(|addr| spawn_metrics_server(addr, Arc::clone(&metrics), shutdown_rx.clone()));

        let mut server_handles = Vec::with_capacity(cfg.server.listen.len());
        for addr in &cfg.server.listen {
            let listener = bind_tcp_listener(*addr, cfg.server.backlog, true)
                .with_context(|| format!("failed to bind {addr}"))?;
            info!(addr = %addr, mode = "multi-thread", workers, "listening");

            let params = ServeParams {
                state: Arc::clone(&state),
                client: client.clone(),
                metrics: Arc::clone(&metrics),
                header_read_timeout: cfg.header_read_timeout(),
                shutdown_timeout: cfg.shutdown_timeout(),
            };
            let rx = shutdown_rx.clone();
            server_handles.push(tokio::spawn(serve_listener(listener, params, rx)));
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
    let metrics = Metrics::new();

    // Coordinator runtime owns AppState (and active health checks), signal handling,
    // SIGHUP reloads, and optional Prometheus metrics endpoint.
    let coord_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to build coordinator runtime")?;

    let state: SharedState = coord_rt.block_on(async {
        let initial_state = AppState::from_config(&cfg)?;
        Ok::<_, anyhow::Error>(Arc::new(ArcSwap::from_pointee(initial_state)))
    })?;

    // Bind SO_REUSEPORT listeners per worker thread on startup so bind errors fail fast.
    let mut worker_handles = Vec::with_capacity(workers);
    for worker_id in 0..workers {
        let state = Arc::clone(&state);
        let metrics = Arc::clone(&metrics);
        let shutdown_rx = shutdown_rx.clone();
        let cfg = cfg.clone();

        let handle = thread::Builder::new()
            .name(format!("dprx-core-{worker_id}"))
            .spawn(move || {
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
                    // Thread-local connection pool avoids cross-core mutex contention.
                    let client = build_client(&cfg.pool);
                    let mut listener_tasks = Vec::with_capacity(cfg.server.listen.len());

                    for addr in &cfg.server.listen {
                        let listener = match bind_tcp_listener(*addr, cfg.server.backlog, true) {
                            Ok(l) => l,
                            Err(e) => {
                                error!(worker_id, addr = %addr, error = %e, "failed to bind SO_REUSEPORT listener");
                                return;
                            }
                        };
                        if worker_id == 0 {
                            info!(addr = %addr, mode = "thread-per-core", workers, "listening");
                        }
                        let params = ServeParams {
                            state: Arc::clone(&state),
                            client: client.clone(),
                            metrics: Arc::clone(&metrics),
                            header_read_timeout: cfg.header_read_timeout(),
                            shutdown_timeout: cfg.shutdown_timeout(),
                        };
                        let rx = shutdown_rx.clone();
                        listener_tasks.push(tokio::spawn(serve_listener(listener, params, rx)));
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
        let metrics_handle = cfg
            .server
            .metrics_listen
            .map(|addr| spawn_metrics_server(addr, Arc::clone(&metrics), shutdown_rx.clone()));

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
