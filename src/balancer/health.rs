//! Periodic active HTTP health checker running as a background Tokio task per upstream.
//!
//! Respects a `watch::Receiver<bool>` shutdown signal so superseded health check tasks
//! exit cleanly on `SIGHUP` hot reload or process termination.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Uri};
use http_body_util::Empty;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::config::HealthCheckConfig;

use super::LoadBalancer;

pub fn spawn_active_health_checker(
    upstream_name: String,
    balancer: Arc<dyn LoadBalancer>,
    cfg: HealthCheckConfig,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(Duration::from_millis(cfg.timeout_ms)));
    connector.set_nodelay(true);

    let client: Client<HttpConnector, Empty<Bytes>> = Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(Duration::from_secs(30))
        .build(connector);

    let interval = Duration::from_secs(cfg.interval_secs);
    let timeout = Duration::from_millis(cfg.timeout_ms);

    tokio::spawn(async move {
        let len = balancer.backends().len();
        let mut ok_streaks = vec![0u32; len];
        let mut fail_streaks = vec![0u32; len];
        let mut is_up = vec![true; len];
        let mut ticker = tokio::time::interval(interval);

        loop {
            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        debug!(upstream = %upstream_name, "stopping active health checker");
                        break;
                    }
                }
                _ = ticker.tick() => {
                    for (idx, backend) in balancer.backends().iter().enumerate() {
                        let uri = match Uri::builder()
                            .scheme("http")
                            .authority(backend.authority.clone())
                            .path_and_query(cfg.path.as_str())
                            .build()
                        {
                            Ok(u) => u,
                            Err(e) => {
                                warn!(
                                    upstream = %upstream_name,
                                    backend = %backend.address,
                                    error = %e,
                                    "failed to build health check URI"
                                );
                                continue;
                            }
                        };

                        let req = match Request::builder().method("GET").uri(uri).body(Empty::new()) {
                            Ok(r) => r,
                            Err(_) => continue,
                        };

                        let healthy_probe = match tokio::time::timeout(timeout, client.request(req)).await {
                            Ok(Ok(resp)) => resp.status().is_success(),
                            _ => false,
                        };

                        if healthy_probe {
                            fail_streaks[idx] = 0;
                            ok_streaks[idx] = ok_streaks[idx].saturating_add(1);
                            if !is_up[idx] && ok_streaks[idx] >= cfg.healthy_threshold {
                                is_up[idx] = true;
                                backend.set_active_healthy(true);
                                info!(
                                    upstream = %upstream_name,
                                    backend = %backend.address,
                                    "backend marked HEALTHY by active health check"
                                );
                            }
                        } else {
                            ok_streaks[idx] = 0;
                            fail_streaks[idx] = fail_streaks[idx].saturating_add(1);
                            if is_up[idx] && fail_streaks[idx] >= cfg.unhealthy_threshold {
                                is_up[idx] = false;
                                backend.set_active_healthy(false);
                                warn!(
                                    upstream = %upstream_name,
                                    backend = %backend.address,
                                    "backend marked UNHEALTHY by active health check"
                                );
                            }
                        }
                    }
                }
            }
        }
    });
}
