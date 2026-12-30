//! Core zero-copy streaming HTTP reverse proxy pipeline.
//!
//! Requests and responses stream directly through [`hyper::body::Incoming`] without
//! buffering full payloads in RAM (`O(1)` memory per in-flight request). Using
//! `Either<TrackedIncoming, Full<Bytes>>` avoids allocating a `BoxBody` per response.
//!
//! Features handled on this pipeline:
//! - HTTP/2 → HTTP/1.1 translation (`:authority` fallback + version normalization)
//! - Fast `Content-Length` + streaming `max_body_size` enforcement (`413 Payload Too Large`)
//! - Optional `X-Request-Id` generation and response echo
//! - Cross-backend idempotent failover retries (`GET`/`HEAD`/`OPTIONS` with empty body)
//! - RFC 9110 hop-by-hop stripping, RFC 7239 `Forwarded`, and HTTP `101` upgrades

pub mod client;
pub mod errors;
pub mod headers;
pub mod upgrade;

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::Bytes;
use http::uri::{PathAndQuery, Scheme, Uri};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Version};
use http_body_util::{Either, Full};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use tracing::debug;

use crate::balancer::Selection;
use crate::config::reload::SharedState;
use crate::metrics::Metrics;

use self::client::{LimitedIncoming, ReloadableClient};

/// Shared per-listener proxy dependencies bundled behind a single `Arc`.
///
/// Cloning one `Arc<ProxyContext>` per incoming request instead of three separate
/// `Arc`s (`state`, `client`, `metrics`) cuts atomic refcount traffic by 3x.
pub struct ProxyContext {
    pub state: SharedState,
    pub client: Arc<ReloadableClient>,
    pub metrics: Arc<Metrics>,
    /// Downstream protocol label (`"http"` or `"https"`) for `Forwarded` / `X-Forwarded-Proto`.
    pub proto: &'static str,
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

struct RetryTemplate {
    method: Method,
    original_uri: Uri,
    base_headers: HeaderMap,
}

#[inline]
fn is_idempotent_method(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// Handles a single incoming HTTP/1.1 or HTTP/2 request by streaming it to the selected upstream.
pub async fn handle_request(
    mut req: Request<Incoming>,
    peer_addr: SocketAddr,
    ctx: Arc<ProxyContext>,
) -> Result<Response<ProxyBody>, std::convert::Infallible> {
    ctx.metrics.inc_requests();
    let started_at = if ctx.metrics.latency_enabled() {
        Some(Instant::now())
    } else {
        None
    };

    let snapshot = ctx.state.load();

    // Fast-reject oversized requests before touching routing or upstream pools.
    if let Some(limit) = snapshot.max_body_size {
        let declared_too_large = req
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|len| len > limit);
        if declared_too_large || req.body().size_hint().lower() > limit {
            let resp = errors::payload_too_large();
            ctx.metrics.record_status(resp.status());
            if let Some(t0) = started_at {
                ctx.metrics.record_latency(t0.elapsed());
            }
            return Ok(resp);
        }
    }

    // Only extract `Host` (or HTTP/2 `:authority`) when virtual hosts, forwarded headers,
    // or HTTP/2 `preserve_host` actually need it.
    let need_host = snapshot.router.has_host_routes()
        || snapshot.add_forwarded_headers
        || req.version() == Version::HTTP_2;
    let original_host: Option<HeaderValue> = if need_host {
        if let Some(h) = req.headers().get(http::header::HOST) {
            Some(h.clone())
        } else {
            req.uri()
                .authority()
                .and_then(|a| HeaderValue::from_str(a.as_str()).ok())
        }
    } else {
        None
    };
    let host_str = original_host.as_ref().and_then(|v| v.to_str().ok());

    let route = match snapshot.router.match_request(host_str, req.uri().path()) {
        Some(r) => r,
        None => {
            let resp = errors::not_found();
            ctx.metrics.record_status(resp.status());
            if let Some(t0) = started_at {
                ctx.metrics.record_latency(t0.elapsed());
            }
            return Ok(resp);
        }
    };

    let req_id = if snapshot.request_id {
        headers::ensure_request_id(req.headers_mut())
    } else {
        None
    };

    let is_upgrade = req.version() == Version::HTTP_11 && upgrade::is_upgrade_request(&req);
    let client_on_upgrade = if is_upgrade {
        Some(hyper::upgrade::on(&mut req))
    } else {
        None
    };

    // Only snapshot retry template when the upstream has multiple targets and the request
    // is idempotent with an empty body — zero overhead on single-backend hot paths.
    let max_attempts = if !is_upgrade
        && snapshot.max_retries > 0
        && route.upstream.backends().len() > 1
        && is_idempotent_method(req.method())
        && req.body().is_end_stream()
    {
        1 + snapshot.max_retries
    } else {
        1
    };

    let retry_template = if max_attempts > 1 {
        Some(RetryTemplate {
            method: req.method().clone(),
            original_uri: req.uri().clone(),
            base_headers: req.headers().clone(),
        })
    } else {
        None
    };

    let client = ctx.client.get(snapshot.pool_generation, &snapshot.pool);
    let mut first_req = Some(req);
    let mut attempt = 0usize;

    loop {
        let selection = match route.upstream.select() {
            Some(sel) => sel,
            None => {
                let resp = errors::service_unavailable();
                ctx.metrics.record_status(resp.status());
                if let Some(t0) = started_at {
                    ctx.metrics.record_latency(t0.elapsed());
                }
                return Ok(attach_req_id(resp, req_id));
            }
        };

        let out_req = if let Some(mut incoming_req) = first_req.take() {
            let target_uri = match build_upstream_uri(
                incoming_req.uri(),
                &selection.backend().authority,
                &route.prefix,
                route.strip_prefix,
            ) {
                Ok(u) => u,
                Err(_) => {
                    let resp = errors::bad_gateway();
                    ctx.metrics.record_status(resp.status());
                    if let Some(t0) = started_at {
                        ctx.metrics.record_latency(t0.elapsed());
                    }
                    return Ok(attach_req_id(resp, req_id));
                }
            };
            *incoming_req.uri_mut() = target_uri;
            *incoming_req.version_mut() = Version::HTTP_11;

            headers::prepare_upstream_request_headers(
                incoming_req.headers_mut(),
                &selection.backend().host_header,
                host_str,
                peer_addr.ip(),
                ctx.proto,
                route.preserve_host,
                is_upgrade,
                snapshot.add_forwarded_headers,
            );
            incoming_req.map(|body| LimitedIncoming::new(body, snapshot.max_body_size))
        } else if let Some(tpl) = &retry_template {
            let target_uri = match build_upstream_uri(
                &tpl.original_uri,
                &selection.backend().authority,
                &route.prefix,
                route.strip_prefix,
            ) {
                Ok(u) => u,
                Err(_) => {
                    let resp = errors::bad_gateway();
                    ctx.metrics.record_status(resp.status());
                    if let Some(t0) = started_at {
                        ctx.metrics.record_latency(t0.elapsed());
                    }
                    return Ok(attach_req_id(resp, req_id));
                }
            };
            let mut r = Request::new(LimitedIncoming::empty());
            *r.method_mut() = tpl.method.clone();
            *r.uri_mut() = target_uri;
            *r.version_mut() = Version::HTTP_11;
            *r.headers_mut() = tpl.base_headers.clone();
            headers::prepare_upstream_request_headers(
                r.headers_mut(),
                &selection.backend().host_header,
                host_str,
                peer_addr.ip(),
                ctx.proto,
                route.preserve_host,
                false,
                snapshot.add_forwarded_headers,
            );
            r
        } else {
            let resp = errors::bad_gateway();
            ctx.metrics.record_status(resp.status());
            if let Some(t0) = started_at {
                ctx.metrics.record_latency(t0.elapsed());
            }
            return Ok(attach_req_id(resp, req_id));
        };

        let upstream_res =
            tokio::time::timeout(snapshot.request_timeout, client.request(out_req)).await;

        let mut resp = match upstream_res {
            Ok(Ok(r)) => {
                route.upstream.record_success(selection.backend());
                r
            }
            Ok(Err(err)) => {
                if is_body_limit_error(&err) {
                    let resp = errors::payload_too_large();
                    ctx.metrics.record_status(resp.status());
                    if let Some(t0) = started_at {
                        ctx.metrics.record_latency(t0.elapsed());
                    }
                    return Ok(attach_req_id(resp, req_id));
                }

                debug!(
                    backend = %selection.backend().address,
                    attempt = attempt + 1,
                    error = %err,
                    "upstream request failed"
                );
                route.upstream.record_failure(selection.backend());

                attempt += 1;
                if attempt < max_attempts && err.is_connect() {
                    ctx.metrics.inc_retries();
                    continue;
                }

                ctx.metrics.inc_upstream_errors();
                let resp = errors::bad_gateway();
                ctx.metrics.record_status(resp.status());
                if let Some(t0) = started_at {
                    ctx.metrics.record_latency(t0.elapsed());
                }
                return Ok(attach_req_id(resp, req_id));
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
                if let Some(t0) = started_at {
                    ctx.metrics.record_latency(t0.elapsed());
                }
                return Ok(attach_req_id(resp, req_id));
            }
        };

        let status = resp.status();
        ctx.metrics.record_status(status);
        if let Some(t0) = started_at {
            ctx.metrics.record_latency(t0.elapsed());
        }

        if status == StatusCode::SWITCHING_PROTOCOLS
            && let Some(client_upgrade) = client_on_upgrade
        {
            let upstream_upgrade = hyper::upgrade::on(&mut resp);
            ctx.metrics.inc_upgrades();
            upgrade::spawn_upgrade_tunnel(client_upgrade, upstream_upgrade, selection);
            let (parts, _body) = resp.into_parts();
            let resp = Response::from_parts(parts, Either::Right(Full::new(Bytes::new())));
            return Ok(attach_req_id(resp, req_id));
        }

        headers::strip_hop_by_hop(resp.headers_mut(), false);
        let resp = resp.map(|body| Either::Left(TrackedIncoming::new(body, selection)));
        return Ok(attach_req_id(resp, req_id));
    }
}

#[inline]
fn attach_req_id(
    mut resp: Response<ProxyBody>,
    req_id: Option<HeaderValue>,
) -> Response<ProxyBody> {
    if let Some(val) = req_id {
        headers::set_response_request_id(resp.headers_mut(), val);
    }
    resp
}

fn is_body_limit_error(err: &hyper_util::client::legacy::Error) -> bool {
    let mut source = std::error::Error::source(err);
    while let Some(s) = source {
        if let Some(body_err) = s.downcast_ref::<client::BodyLimitError>()
            && matches!(body_err, client::BodyLimitError::LimitExceeded)
        {
            return true;
        }
        source = s.source();
    }
    false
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
