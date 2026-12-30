//! HTTP header sanitization (RFC 9110 §7.6.1), proxy tracing headers (RFC 7239),
//! and optional `X-Request-Id` propagation.
//!
//! # Hot-path optimizations
//!
//! - Standard hop-by-hop headers are stored as pre-validated `static HeaderName` items
//!   so `HeaderMap::remove` skips string parsing on every request.
//! - [`strip_hop_by_hop`] only allocates a `Vec` when `Connection` names custom
//!   non-standard hop-by-hop headers (skipping common tokens like `keep-alive` and `close`).
//! - The upstream `Host` header is passed as a pre-built `&HeaderValue` from `Backend`.

use std::net::IpAddr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use http::header::{self, HeaderMap, HeaderName, HeaderValue};

static X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
static X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
static X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
static X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
static KEEP_ALIVE: HeaderName = HeaderName::from_static("keep-alive");
static TRAILERS: HeaderName = HeaderName::from_static("trailers");
static VIA_VALUE: HeaderValue = HeaderValue::from_static("1.1 dprx");

static REQ_ID_COUNTER: AtomicU64 = AtomicU64::new(1);
static INSTANCE_PREFIX: OnceLock<u64> = OnceLock::new();

fn instance_prefix() -> u64 {
    *INSTANCE_PREFIX.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let pid = u64::from(std::process::id());
        nanos ^ (pid.rotate_left(32))
    })
}

/// Preserves an existing `X-Request-Id` header or generates a fast lock-free 128-bit hex ID.
/// Returns the header value so it can also be echoed on the response.
#[inline]
pub fn ensure_request_id(headers: &mut HeaderMap) -> Option<HeaderValue> {
    if let Some(existing) = headers.get(&X_REQUEST_ID) {
        return Some(existing.clone());
    }
    let seq = REQ_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let prefix = instance_prefix();
    let id = format!("{prefix:016x}{seq:016x}");
    if let Ok(val) = HeaderValue::from_str(&id) {
        headers.insert(X_REQUEST_ID.clone(), val.clone());
        return Some(val);
    }
    None
}

/// Echoes a request ID onto the outgoing client response.
#[inline]
pub fn set_response_request_id(headers: &mut HeaderMap, val: HeaderValue) {
    headers.insert(X_REQUEST_ID.clone(), val);
}

/// Removes RFC 9110 §7.6.1 hop-by-hop headers and any custom header names listed inside
/// `Connection`. When `preserve_upgrade` is `true`, `Connection` and `Upgrade` are kept
/// intact so HTTP/1.1 `101 Switching Protocols` handshakes reach the upstream.
#[inline]
pub fn strip_hop_by_hop(headers: &mut HeaderMap, preserve_upgrade: bool) {
    if headers.contains_key(header::CONNECTION) {
        let mut nominated: Vec<HeaderName> = Vec::new();
        for val in headers.get_all(header::CONNECTION) {
            if let Ok(raw) = val.to_str() {
                for token in raw.split(',') {
                    let name = token.trim();
                    // Fast-skip common tokens that are either removed below or preserved.
                    if name.is_empty()
                        || name.eq_ignore_ascii_case("keep-alive")
                        || name.eq_ignore_ascii_case("close")
                        || (preserve_upgrade && name.eq_ignore_ascii_case("upgrade"))
                    {
                        continue;
                    }
                    if let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) {
                        nominated.push(header_name);
                    }
                }
            }
        }
        for name in nominated {
            headers.remove(&name);
        }
    }

    headers.remove(&header::PROXY_AUTHENTICATE);
    headers.remove(&header::PROXY_AUTHORIZATION);
    headers.remove(&header::TE);
    headers.remove(&header::TRAILER);
    headers.remove(&TRAILERS);
    headers.remove(&header::TRANSFER_ENCODING);
    headers.remove(&KEEP_ALIVE);

    if !preserve_upgrade {
        headers.remove(&header::CONNECTION);
        headers.remove(&header::UPGRADE);
    }
}

/// Sanitizes hop-by-hop headers, updates `Host`, and optionally appends RFC 7239 /
/// `X-Forwarded-*` / `Via` headers before forwarding a request to an upstream backend.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn prepare_upstream_request_headers(
    headers: &mut HeaderMap,
    upstream_host_header: &HeaderValue,
    original_host: Option<&str>,
    client_ip: IpAddr,
    proto: &'static str,
    preserve_host: bool,
    is_upgrade: bool,
    add_forwarded_headers: bool,
) {
    strip_hop_by_hop(headers, is_upgrade);

    if !preserve_host {
        headers.insert(header::HOST, upstream_host_header.clone());
    } else if !headers.contains_key(header::HOST)
        && let Some(host) = original_host
        && let Ok(v) = HeaderValue::from_str(host)
    {
        // HTTP/2 clients send `:authority` instead of `Host`; synthesize `Host` for HTTP/1.1 upstreams.
        headers.insert(header::HOST, v);
    }

    if !add_forwarded_headers {
        return;
    }

    // X-Forwarded-For: append client IP to any existing chain.
    let ip_str = client_ip.to_string();
    let xff_value = match headers.get(&X_FORWARDED_FOR).and_then(|v| v.to_str().ok()) {
        Some(existing) if !existing.is_empty() => format!("{existing}, {ip_str}"),
        _ => ip_str.clone(),
    };
    if let Ok(v) = HeaderValue::from_str(&xff_value) {
        headers.insert(X_FORWARDED_FOR.clone(), v);
    }

    headers.insert(X_FORWARDED_PROTO.clone(), HeaderValue::from_static(proto));

    if let Some(host) = original_host
        && let Ok(v) = HeaderValue::from_str(host)
    {
        headers.insert(X_FORWARDED_HOST.clone(), v);
    }

    // RFC 7239 Forwarded header (quote IPv6 literals per §6.3).
    let formatted_for = match client_ip {
        IpAddr::V4(_) => ip_str,
        IpAddr::V6(_) => format!("\"[{ip_str}]\""),
    };
    let forwarded_entry = match original_host {
        Some(host) if !host.is_empty() => {
            let escaped = host.replace('\\', "\\\\").replace('"', "\\\"");
            format!("for={formatted_for};proto={proto};host=\"{escaped}\"")
        }
        _ => format!("for={formatted_for};proto={proto}"),
    };
    if let Ok(v) = HeaderValue::from_str(&forwarded_entry) {
        headers.append(header::FORWARDED, v);
    }

    headers.append(header::VIA, VIA_VALUE.clone());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn strips_standard_and_connection_nominated_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("close, X-Custom-Hop"),
        );
        headers.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        headers.insert("x-custom-hop", HeaderValue::from_static("secret"));
        headers.insert("x-keep-me", HeaderValue::from_static("ok"));
        headers.insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );

        strip_hop_by_hop(&mut headers, false);

        assert!(!headers.contains_key(header::CONNECTION));
        assert!(!headers.contains_key("keep-alive"));
        assert!(!headers.contains_key("x-custom-hop"));
        assert!(!headers.contains_key(header::TRANSFER_ENCODING));
        assert_eq!(headers.get("x-keep-me").unwrap(), "ok");
    }

    #[test]
    fn preserves_upgrade_headers_when_upgrading() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("Upgrade, X-Hop"),
        );
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert("x-hop", HeaderValue::from_static("drop"));

        strip_hop_by_hop(&mut headers, true);

        assert!(headers.contains_key(header::CONNECTION));
        assert!(headers.contains_key(header::UPGRADE));
        assert!(!headers.contains_key("x-hop"));
    }

    #[test]
    fn appends_forwarded_and_x_forwarded_for_with_https_proto() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.10"));
        let upstream_host = HeaderValue::from_static("127.0.0.1:9001");

        prepare_upstream_request_headers(
            &mut headers,
            &upstream_host,
            Some("api.example.com"),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            "https",
            false,
            false,
            true,
        );

        assert_eq!(headers.get(header::HOST).unwrap(), "127.0.0.1:9001");
        assert_eq!(
            headers.get("x-forwarded-for").unwrap(),
            "203.0.113.10, 10.0.0.2"
        );
        assert_eq!(headers.get("x-forwarded-proto").unwrap(), "https");
        assert_eq!(headers.get("x-forwarded-host").unwrap(), "api.example.com");
        assert_eq!(
            headers.get(header::FORWARDED).unwrap(),
            "for=10.0.0.2;proto=https;host=\"api.example.com\""
        );
        assert_eq!(headers.get(header::VIA).unwrap(), "1.1 dprx");
    }

    #[test]
    fn request_id_preserves_existing_or_generates_hex() {
        let mut h1 = HeaderMap::new();
        let generated = ensure_request_id(&mut h1).expect("generated");
        assert_eq!(generated.to_str().unwrap().len(), 32);
        assert_eq!(h1.get("x-request-id").unwrap(), &generated);

        let mut h2 = HeaderMap::new();
        h2.insert("x-request-id", HeaderValue::from_static("client-trace-42"));
        let kept = ensure_request_id(&mut h2).expect("kept");
        assert_eq!(kept, "client-trace-42");
    }
}
