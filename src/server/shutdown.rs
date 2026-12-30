//! Cross-platform graceful shutdown signal handling and HTTP/1.1 connection draining.
//!
//! Hyper's `http1::UpgradeableConnection` does not implement `hyper-util`'s
//! `GracefulConnection` trait directly, so [`ConnectionTracker`] coordinates graceful
//! drain via a lightweight `tokio::sync::watch` channel while keeping pure HTTP/1.1
//! without HTTP/2 auto-detection overhead.

use std::time::Duration;

use tokio::sync::watch;
use tracing::{info, warn};

/// Tracks active HTTP connections (including `http1::UpgradeableConnection`)
/// and waits for them to drain cleanly up to a configured timeout.
pub struct ConnectionTracker {
    tx: watch::Sender<()>,
}

impl ConnectionTracker {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(());
        Self { tx }
    }

    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.tx.subscribe()
    }

    pub async fn drain_with_timeout(self, timeout: Duration) {
        let _ = self.tx.send(());
        tokio::select! {
            () = self.tx.closed() => {
                info!("all active connections drained gracefully");
            }
            () = tokio::time::sleep(timeout) => {
                warn!(timeout_secs = timeout.as_secs(), "graceful shutdown timed out; dropping remaining connections");
            }
        }
    }
}

impl Default for ConnectionTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Waits for `SIGINT` (Ctrl+C) or Unix `SIGTERM`.
pub async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => {
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
