//! Core zero-copy streaming HTTP reverse proxy pipeline.
//!
//! Requests and responses stream directly through [`hyper::body::Incoming`] without
//! buffering full payloads in RAM (`O(1)` memory per in-flight request). Using
//! `Either<TrackedIncoming, Full<Bytes>>` avoids allocating a `BoxBody` per response.

pub mod client;
pub mod errors;
pub mod headers;
pub mod upgrade;

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::uri::{PathAndQuery, Scheme, Uri};
use http::{Request, Response, StatusCode};
use http_body_util::{Either, Full};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use tracing::debug;

use crate::balancer::Selection;
use crate::config::reload::SharedState;
use crate::metrics::Metrics;

use self::client::ProxyClient;

/// Shared per-listener proxy dependencies bundled behind a single `Arc`.
///
/// Cloning one `Arc<ProxyContext>` per incoming request instead of three separate
/// `Arc`s (`state`, `client`, `metrics`) cuts atomic refcount traffic by 3x.
pub struct ProxyContext {
    pub state: SharedState,
    pub client: ProxyClient,
    pub metrics: Arc<Metrics>,
}

/// Zero-allocation streaming body enum (avoids `BoxBody` heap allocation per request).
pub type ProxyBody = Either<TrackedIncoming, Full<Bytes>>;

/// Wraps Hyper's `Incoming` response body together with the backend's [`Selection`]
/// so `least_connections` stays accurate until the very last byte of the response
/// stream is delivered (or the client disconnects).
pub struct TrackedIncoming {
    inner: Incoming,
    _selection: Selection,
}

impl TrackedIncoming {
    #[inline]
    pub fn new(inner: Incoming, selection: Selection) -> Self {
        Self {
            inner,
            _selection: selection,
        }
    }
}

impl Body for TrackedIncoming {
    type Data = Bytes;
    type Error = hyper::Error;

    #[inline]
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Handles a single incoming HTTP request by streaming it to the selected upstream.
pub async fn handle_request(
    mut req: Request<Incoming>,
    peer_addr: SocketAddr,
    ctx: Arc<ProxyContext>,
) -> Result<Response<ProxyBody>, std::convert::Infallible> {
    ctx.metrics.inc_requests();
    let snapshot = ctx.state.load();

    // Only clone `Host` (a ref-counted `HeaderValue`, never a heap `String`) when
    // virtual-host routing or forwarded headers actually need it.
    let original_host = if snapshot.router.has_host_routes() || snapshot.add_forwarded_headers {
        req.headers().get(http::header::HOST).cloned()
    } else {
        None
    };
    let host_str = original_host.as_ref().and_then(|v| v.to_str().ok());

    let route = match snapshot.router.match_request(host_str, req.uri().path()) {
        Some(r) => r,
        None => {
            let resp = errors::not_found();
            ctx.metrics.record_status(resp.status());
            return Ok(resp);
        }
    };

    let selection = match route.upstream.select() {
        Some(sel) => sel,
        None => {
            let resp = errors::service_unavailable();
            ctx.metrics.record_status(resp.status());
            return Ok(resp);
        }
    };

    let is_upgrade = upgrade::is_upgrade_request(&req);
    let client_on_upgrade = if is_upgrade {
        Some(hyper::upgrade::on(&mut req))
    } else {
        None
    };

    // Build target URI using the backend's pre-parsed Authority.
    let target_uri = match build_upstream_uri(
        req.uri(),
        &selection.backend().authority,
        &route.prefix,
        route.strip_prefix,
    ) {
        Ok(u) => u,
        Err(_) => {
            let resp = errors::bad_gateway();
            ctx.metrics.record_status(resp.status());
            return Ok(resp);
        }
    };
    *req.uri_mut() = target_uri;

    headers::prepare_upstream_request_headers(
        req.headers_mut(),
        &selection.backend().host_header,
        host_str,
        peer_addr.ip(),
        route.preserve_host,
        is_upgrade,
        snapshot.add_forwarded_headers,
    );

    let upstream_res =
        tokio::time::timeout(snapshot.request_timeout, ctx.client.request(req)).await;

    let mut resp = match upstream_res {
        Ok(Ok(r)) => {
            route.upstream.record_success(selection.backend());
            r
        }
        Ok(Err(err)) => {
            debug!(
                backend = %selection.backend().address,
                error = %err,
                "upstream request failed"
            );
            route.upstream.record_failure(selection.backend());
            ctx.metrics.inc_upstream_errors();
            let resp = errors::bad_gateway();
            ctx.metrics.record_status(resp.status());
            return Ok(resp);
        }
        Err(_) => {
            debug!(
                backend = %selection.backend().address,
                "upstream request timed out"
            );
            route.upstream.record_failure(selection.backend());
            ctx.metrics.inc_upstream_timeouts();
            let resp = errors::gateway_timeout();
            ctx.metrics.record_status(resp.status());
            return Ok(resp);
        }
    };

    let status = resp.status();
    ctx.metrics.record_status(status);

    if status == StatusCode::SWITCHING_PROTOCOLS
        && let Some(client_upgrade) = client_on_upgrade
    {
        let upstream_upgrade = hyper::upgrade::on(&mut resp);
        ctx.metrics.inc_upgrades();
        upgrade::spawn_upgrade_tunnel(client_upgrade, upstream_upgrade, selection);
        let (parts, _body) = resp.into_parts();
        return Ok(Response::from_parts(
            parts,
            Either::Right(Full::new(Bytes::new())),
        ));
    }

    headers::strip_hop_by_hop(resp.headers_mut(), false);
    let resp = resp.map(|body| Either::Left(TrackedIncoming::new(body, selection)));
    Ok(resp)
}

#[inline]
fn build_upstream_uri(
    original: &Uri,
    authority: &http::uri::Authority,
    prefix: &str,
    strip_prefix: bool,
) -> Result<Uri, http::Error> {
    if !strip_prefix || prefix == "/" {
        // Fast path: clone the pre-parsed `PathAndQuery` directly without re-parsing.
        let pq = original
            .path_and_query()
            .cloned()
            .unwrap_or_else(|| PathAndQuery::from_static("/"));
        return Uri::builder()
            .scheme(Scheme::HTTP)
            .authority(authority.clone())
            .path_and_query(pq)
            .build();
    }

    let raw_pq = original
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let (path, query) = match raw_pq.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_pq, None),
    };

    let stripped = path.strip_prefix(prefix).unwrap_or(path);
    let normalized = if stripped.is_empty() { "/" } else { stripped };

    let new_pq = match query {
        Some(q) => format!("{normalized}?{q}"),
        None => normalized.to_string(),
    };

    let pq: PathAndQuery = new_pq
        .parse()
        .unwrap_or_else(|_| PathAndQuery::from_static("/"));
    Uri::builder()
        .scheme(Scheme::HTTP)
        .authority(authority.clone())
        .path_and_query(pq)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_upstream_uri_with_and_without_strip_prefix() {
        let auth: http::uri::Authority = "127.0.0.1:9001".parse().expect("auth");
        let orig: Uri = "/v1/users?active=true".parse().expect("uri");

        let keep = build_upstream_uri(&orig, &auth, "/v1", false).expect("keep");
        assert_eq!(
            keep.to_string(),
            "http://127.0.0.1:9001/v1/users?active=true"
        );

        let stripped = build_upstream_uri(&orig, &auth, "/v1", true).expect("stripped");
        assert_eq!(
            stripped.to_string(),
            "http://127.0.0.1:9001/users?active=true"
        );

        let exact: Uri = "/v1?a=1".parse().expect("exact");
        let stripped_exact =
            build_upstream_uri(&exact, &auth, "/v1", true).expect("exact stripped");
        assert_eq!(stripped_exact.to_string(), "http://127.0.0.1:9001/?a=1");
    }
}
