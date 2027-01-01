//! TCP listener setup (`socket2`), admission control (`max_connections`),
//! plain HTTP/1.1 accept loop, and TLS + HTTP/2 (`ALPN`) accept loop.

pub mod acme;
pub mod runtime;
pub mod shutdown;
pub mod tls;

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tracing::{debug, error, warn};

use self::shutdown::ConnectionTracker;
use crate::config::reload::SharedState;
use crate::metrics::{ActiveConnectionGuard, Metrics};
use crate::proxy::client::ReloadableClient;
use crate::proxy::{ProxyContext, handle_request};

/// Creates a non-blocking TCP listener supporting IPv4/IPv6, `SO_REUSEADDR`,
/// optional `SO_REUSEPORT` (Unix), and a high listen backlog.
pub fn bind_tcp_listener(
    addr: SocketAddr,
    backlog: u32,
    reuse_port: bool,
) -> io::Result<TcpListener> {
    let domain = Domain::for_address(addr);
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;

    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    if reuse_port {
        socket.set_reuse_port(true)?;
    }
    #[cfg(not(unix))]
    let _ = reuse_port;

    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    let backlog_i32 = backlog.min(i32::MAX as u32) as i32;
    socket.listen(backlog_i32)?;

    let std_listener: std::net::TcpListener = socket.into();
    TcpListener::from_std(std_listener)
}

/// Parameters passed to [`serve_listener`] and [`serve_tls_listener`].
pub struct ServeParams {
    pub state: SharedState,
    pub client: Arc<ReloadableClient>,
    pub metrics: Arc<Metrics>,
    pub header_read_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub conn_limiter: Option<Arc<Semaphore>>,
}

/// Accepts plain HTTP/1.1 connections on `listener` with keep-alive, `writev`,
/// upgrade support, optional `max_connections` enforcement, and graceful drain.
pub async fn serve_listener(
    listener: TcpListener,
    params: ServeParams,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let tracker = ConnectionTracker::new();
    let ctx = Arc::new(ProxyContext {
        state: params.state,
        client: params.client,
        metrics: params.metrics,
        proto: "http",
    });

    // NOTE: `.timer(TokioTimer::new())` is required in Hyper 1.x before setting
    // `.header_read_timeout(...)`; omitting it causes a runtime panic.
    let mut http1 = hyper::server::conn::http1::Builder::new();
    http1
        .keep_alive(true)
        .pipeline_flush(true)
        .writev(true)
        .timer(TokioTimer::new())
        .header_read_timeout(params.header_read_timeout);

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer_addr) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        error!(error = %e, "accept error");
                        continue;
                    }
                };

                let permit = match &params.conn_limiter {
                    Some(sem) => match sem.clone().try_acquire_owned() {
                        Ok(p) => Some(p),
                        Err(_) => {
                            ctx.metrics.inc_rejected_connections();
                            debug!(peer = %peer_addr, "rejected connection: max_connections reached");
                            drop(stream);
                            continue;
                        }
                    },
                    None => None,
                };

                if let Err(e) = stream.set_nodelay(true) {
                    debug!(peer = %peer_addr, error = %e, "failed to set TCP_NODELAY");
                }

                let io = TokioIo::new(stream);
                let conn_ctx = Arc::clone(&ctx);
                let conn_guard = ActiveConnectionGuard::new(Arc::clone(&ctx.metrics));
                let mut drain_rx = tracker.subscribe();

                let service = service_fn(move |req| {
                    handle_request(req, peer_addr, Arc::clone(&conn_ctx))
                });

                let conn = http1.serve_connection(io, service).with_upgrades();

                tokio::spawn(async move {
                    let _permit = permit;
                    let _conn_guard = conn_guard;
                    let mut conn = std::pin::pin!(conn);
                    let res = tokio::select! {
                        r = &mut conn => r,
                        _ = drain_rx.changed() => {
                            conn.as_mut().graceful_shutdown();
                            conn.await
                        }
                    };
                    if let Err(e) = res {
                        debug!(peer = %peer_addr, error = %e, "connection closed with error");
                    }
                });
            }
        }
    }

    drop(listener);
    tracker.drain_with_timeout(params.shutdown_timeout).await;
}

/// Accepts TLS connections on `listener`, negotiating HTTP/2 or HTTP/1.1 via ALPN
/// (`hyper_util::server::conn::auto::Builder`), loading the latest [`tokio_rustls::TlsAcceptor`]
/// from `ArcSwap<AppState>` on every handshake so `SIGHUP` rotates certificates live.
pub async fn serve_tls_listener(
    listener: TcpListener,
    params: ServeParams,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let tracker = ConnectionTracker::new();
    let ctx = Arc::new(ProxyContext {
        state: params.state,
        client: params.client,
        metrics: params.metrics,
        proto: "https",
    });

    let mut auto_builder = auto::Builder::new(TokioExecutor::new());
    auto_builder
        .http1()
        .keep_alive(true)
        .pipeline_flush(true)
        .writev(true)
        .timer(TokioTimer::new())
        .header_read_timeout(params.header_read_timeout);
    auto_builder
        .http2()
        .adaptive_window(true)
        .max_concurrent_streams(256)
        .keep_alive_interval(Some(Duration::from_secs(30)))
        .keep_alive_timeout(Duration::from_secs(20))
        .timer(TokioTimer::new());

    let auto_builder = Arc::new(auto_builder);

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer_addr) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        error!(error = %e, "TLS accept error");
                        continue;
                    }
                };

                let permit = match &params.conn_limiter {
                    Some(sem) => match sem.clone().try_acquire_owned() {
                        Ok(p) => Some(p),
                        Err(_) => {
                            ctx.metrics.inc_rejected_connections();
                            debug!(peer = %peer_addr, "rejected TLS connection: max_connections reached");
                            drop(stream);
                            continue;
                        }
                    },
                    None => None,
                };

                if let Err(e) = stream.set_nodelay(true) {
                    debug!(peer = %peer_addr, error = %e, "failed to set TCP_NODELAY");
                }

                let acceptor = match ctx.state.load().tls_acceptor.clone() {
                    Some(a) => a,
                    None => {
                        warn!(peer = %peer_addr, "dropping TLS connection: [tls] removed during reload");
                        drop(stream);
                        continue;
                    }
                };

                let conn_ctx = Arc::clone(&ctx);
                let builder = Arc::clone(&auto_builder);
                let conn_guard = ActiveConnectionGuard::new(Arc::clone(&ctx.metrics));
                let mut drain_rx = tracker.subscribe();
                let handshake_timeout = params.header_read_timeout;

                tokio::spawn(async move {
                    let _permit = permit;
                    let _conn_guard = conn_guard;

                    let tls_stream = match tokio::time::timeout(
                        handshake_timeout,
                        acceptor.accept(stream),
                    )
                    .await
                    {
                        Ok(Ok(s)) => {
                            conn_ctx.metrics.inc_tls_handshakes();
                            s
                        }
                        Ok(Err(e)) => {
                            conn_ctx.metrics.inc_tls_handshake_errors();
                            debug!(peer = %peer_addr, error = %e, "TLS handshake failed");
                            return;
                        }
                        Err(_) => {
                            conn_ctx.metrics.inc_tls_handshake_errors();
                            debug!(peer = %peer_addr, "TLS handshake timed out");
                            return;
                        }
                    };

                    let io = TokioIo::new(tls_stream);
                    let service = service_fn(move |req| {
                        handle_request(req, peer_addr, Arc::clone(&conn_ctx))
                    });

                    let conn = builder
                        .serve_connection_with_upgrades(io, service)
                        .into_owned();
                    let mut conn = std::pin::pin!(conn);
                    let res = tokio::select! {
                        r = &mut conn => r,
                        _ = drain_rx.changed() => {
                            conn.as_mut().graceful_shutdown();
                            conn.await
                        }
                    };
                    if let Err(e) = res {
                        debug!(peer = %peer_addr, error = %e, "TLS connection closed with error");
                    }
                });
            }
        }
    }

    drop(listener);
    tracker.drain_with_timeout(params.shutdown_timeout).await;
}
