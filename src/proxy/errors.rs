//! Static plain-text HTTP error, redirect, rate-limit, and ACME challenge responses.

use bytes::Bytes;
use http::{HeaderValue, Response, StatusCode, header};
use http_body_util::Full;

use super::ProxyBody;

fn plain_response(status: StatusCode, body: &'static [u8]) -> Response<ProxyBody> {
    let mut resp = Response::new(ProxyBody::Full(Full::new(Bytes::from_static(body))));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

#[inline]
pub fn not_found() -> Response<ProxyBody> {
    plain_response(StatusCode::NOT_FOUND, b"404 Not Found\n")
}

#[inline]
pub fn payload_too_large() -> Response<ProxyBody> {
    plain_response(StatusCode::PAYLOAD_TOO_LARGE, b"413 Payload Too Large\n")
}

#[inline]
pub fn too_many_requests(retry_after_secs: u64) -> Response<ProxyBody> {
    let mut resp = plain_response(StatusCode::TOO_MANY_REQUESTS, b"429 Too Many Requests\n");
    if let Ok(val) = HeaderValue::from_str(&retry_after_secs.max(1).to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

#[inline]
pub fn bad_gateway() -> Response<ProxyBody> {
    plain_response(StatusCode::BAD_GATEWAY, b"502 Bad Gateway\n")
}

#[inline]
pub fn service_unavailable() -> Response<ProxyBody> {
    plain_response(
        StatusCode::SERVICE_UNAVAILABLE,
        b"503 Service Unavailable\n",
    )
}

#[inline]
pub fn gateway_timeout() -> Response<ProxyBody> {
    plain_response(StatusCode::GATEWAY_TIMEOUT, b"504 Gateway Timeout\n")
}

/// Returns a `308 Permanent Redirect` to `location` (used by `redirect_http_to_https`).
pub fn permanent_redirect(location: &str) -> Response<ProxyBody> {
    let mut resp = Response::new(ProxyBody::Full(Full::new(Bytes::new())));
    *resp.status_mut() = StatusCode::PERMANENT_REDIRECT;
    if let Ok(val) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, val);
    }
    resp
}

/// Returns a `200 OK` plain-text response carrying an ACME HTTP-01 key authorization.
pub fn acme_challenge_response(key_auth: String) -> Response<ProxyBody> {
    let mut resp = Response::new(ProxyBody::Full(Full::new(Bytes::from(key_auth))));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    resp
}
