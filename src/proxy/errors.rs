//! Static plain-text HTTP error responses (`404`, `413`, `502`, `503`, `504`) with zero heap allocation.

use bytes::Bytes;
use http::{Response, StatusCode, header};
use http_body_util::{Either, Full};

use super::ProxyBody;

fn plain_response(status: StatusCode, body: &'static [u8]) -> Response<ProxyBody> {
    let mut resp = Response::new(Either::Right(Full::new(Bytes::from_static(body))));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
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
