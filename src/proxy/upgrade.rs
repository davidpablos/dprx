//! HTTP/1.1 upgrade detection and bidirectional TCP tunneling (`101 Switching Protocols`).

use http::{Request, header};
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use tracing::debug;

use crate::balancer::Selection;

/// Checks whether a request asks for an HTTP/1.1 protocol upgrade (e.g., WebSocket).
#[inline]
pub fn is_upgrade_request<B>(req: &Request<B>) -> bool {
    if !req.headers().contains_key(header::UPGRADE) {
        return false;
    }
    req.headers()
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|val| {
            val.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        })
}

/// Spawns a background task that bidirectionally copies bytes between the upgraded
/// client and upstream TCP streams until either side closes.
///
/// The [`Selection`] is moved into the task so `least_connections` counts the tunnel
/// as active for its entire lifetime and decrements automatically on close.
pub fn spawn_upgrade_tunnel(
    client_upgrade: OnUpgrade,
    upstream_upgrade: OnUpgrade,
    selection: Selection,
) {
    tokio::spawn(async move {
        let _selection = selection;
        let (client_io, upstream_io) = match tokio::try_join!(client_upgrade, upstream_upgrade) {
            Ok((c, u)) => (TokioIo::new(c), TokioIo::new(u)),
            Err(e) => {
                debug!(error = %e, "upgrade handshake failed");
                return;
            }
        };

        let mut client_io = client_io;
        let mut upstream_io = upstream_io;
        if let Err(e) = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_io).await {
            debug!(error = %e, "upgrade tunnel closed with error");
        }
    });
}
