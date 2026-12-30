//! TCP listener setup (`socket2`) and HTTP/1.1 connection accept loop.

pub mod runtime;
pub mod shutdown;

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{debug, error};

use self::shutdown::ConnectionTracker;
use crate::config::reload::SharedState;
use crate::metrics::{ActiveConnectionGuard, Metrics};
use crate::proxy::client::ProxyClient;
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

/// Parameters passed to [`serve_listener`].
pub struct ServeParams {
    pub state: SharedState,
    pub client: ProxyClient,
    pub metrics: Arc<Metrics>,
    pub header_read_timeout: Duration,
    pub shutdown_timeout: Duration,
}

/// Accepts connections on `listener`, serves HTTP/1.1 with keep-alive and upgrade support,
/// and drains in-flight requests cleanly when `shutdown_rx` turns `true`.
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
    });

    // NOTE: `.timer(TokioTimer::new())` is required in Hyper 1.x before setting
    // `.header_read_timeout(...)`; omitting it causes a runtime panic.
    let mut http1 = hyper::server::conn::http1::Builder::new();
    http1
        .keep_alive(true)
        .pipeline_flush(true)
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
