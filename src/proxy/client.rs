//! Pooled keep-alive HTTP/1.1 upstream client built on `hyper-util`.

use std::time::Duration;

use hyper::body::Incoming;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};

use crate::config::PoolConfig;

pub type ProxyClient = Client<HttpConnector, Incoming>;

/// Builds a keep-alive pooled Hyper 1.x HTTP client.
///
/// NOTE: `pool_timer(TokioTimer::new())` is mandatory in Hyper 1.x whenever
/// `pool_idle_timeout` is configured; omitting it causes a runtime panic.
pub fn build_client(pool: &PoolConfig) -> ProxyClient {
    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    connector.set_keepalive(Some(Duration::from_secs(60)));
    connector.set_connect_timeout(Some(Duration::from_millis(pool.connect_timeout_ms)));
    connector.enforce_http(true);

    Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(Duration::from_secs(pool.idle_timeout_secs))
        .pool_max_idle_per_host(pool.max_idle_per_host)
        .http1_title_case_headers(false)
        .build(connector)
}
