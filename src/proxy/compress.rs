//! Dynamic streaming HTTP response compression (`zstd`, `br`, `gzip`).
//!
//! Negotiates `Accept-Encoding` per RFC 9110 §12.5.3 (preferring `zstd` > `br` > `gzip` on
//! equal quality weights), skips non-compressible MIME types, tiny responses, `HEAD`/`204`/`304`,
//! already-encoded responses, and `Cache-Control: no-transform`, and compresses frames in streaming
//! fashion (`O(1)` memory) while preserving the RAII [`crate::balancer::Selection`] guard until
//! the compressed stream finishes.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use async_compression::Level;
use async_compression::tokio::bufread::{BrotliEncoder, GzipEncoder, ZstdEncoder};
use bytes::Bytes;
use futures_core::Stream;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use hyper::body::{Body, Frame, SizeHint};
use tokio_util::io::{ReaderStream, StreamReader};

use crate::config::CompressionConfig;
use crate::proxy::TrackedIncoming;

const COMPRESSED_CHUNK_SIZE: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Zstd,
    Brotli,
    Gzip,
}

impl Encoding {
    #[inline]
    pub fn header_value(self) -> HeaderValue {
        match self {
            Encoding::Zstd => HeaderValue::from_static("zstd"),
            Encoding::Brotli => HeaderValue::from_static("br"),
            Encoding::Gzip => HeaderValue::from_static("gzip"),
        }
    }
}

/// Negotiates the best enabled compression codec from `Accept-Encoding`.
pub fn negotiate_encoding(
    accept_encoding: Option<&HeaderValue>,
    cfg: &CompressionConfig,
) -> Option<Encoding> {
    if !cfg.enabled {
        return None;
    }
    let raw = accept_encoding?.to_str().ok()?;

    let mut q_zstd: Option<f32> = None;
    let mut q_br: Option<f32> = None;
    let mut q_gzip: Option<f32> = None;
    let mut q_any: Option<f32> = None;

    for part in raw.split(',') {
        let mut iter = part.split(';');
        let token = iter.next()?.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        let mut q: f32 = 1.0;
        for param in iter {
            let p = param.trim();
            if let Some(val) = p.strip_prefix("q=").or_else(|| p.strip_prefix("Q="))
                && let Ok(parsed) = val.trim().parse::<f32>()
                && parsed.is_finite()
                && (0.0..=1.0).contains(&parsed)
            {
                q = parsed;
            }
        }
        match token.as_str() {
            "zstd" => q_zstd = Some(q),
            "br" => q_br = Some(q),
            "gzip" | "x-gzip" => q_gzip = Some(q),
            "*" => q_any = Some(q),
            _ => {}
        }
    }

    let candidates = [
        (Encoding::Zstd, cfg.zstd, q_zstd.or(q_any).unwrap_or(0.0)),
        (Encoding::Brotli, cfg.brotli, q_br.or(q_any).unwrap_or(0.0)),
        (Encoding::Gzip, cfg.gzip, q_gzip.or(q_any).unwrap_or(0.0)),
    ];

    let mut best: Option<(Encoding, f32)> = None;
    for (enc, enabled, q) in candidates {
        if !enabled || q <= 0.0 {
            continue;
        }
        match best {
            Some((_, best_q)) if q <= best_q => {}
            _ => best = Some((enc, q)),
        }
    }
    best.map(|(enc, _)| enc)
}

/// Returns `true` when the response metadata permits dynamic compression.
pub fn should_compress(
    method: &Method,
    headers: &HeaderMap,
    status: StatusCode,
    cfg: &CompressionConfig,
) -> bool {
    if !cfg.enabled
        || *method == Method::HEAD
        || status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        return false;
    }

    // Never double-compress or transform explicitly protected responses.
    if headers.contains_key(header::CONTENT_ENCODING) {
        return false;
    }
    if let Some(cc) = headers
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        && cc.to_ascii_lowercase().contains("no-transform")
    {
        return false;
    }

    // Skip tiny responses when Content-Length is known.
    if let Some(cl) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        && cl < cfg.min_size_bytes
    {
        return false;
    }

    is_compressible_content_type(headers.get(header::CONTENT_TYPE))
}

/// Checks whether a MIME `Content-Type` benefits from lossless compression.
pub fn is_compressible_content_type(content_type: Option<&HeaderValue>) -> bool {
    let Some(raw) = content_type.and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let mime = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.starts_with("text/") {
        return true;
    }
    matches!(
        mime.as_str(),
        "application/json"
            | "application/javascript"
            | "application/x-javascript"
            | "application/xml"
            | "application/xhtml+xml"
            | "application/rss+xml"
            | "application/atom+xml"
            | "application/wasm"
            | "image/svg+xml"
    ) || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

/// Updates response headers when dynamic compression is applied.
pub fn apply_compression_headers(headers: &mut HeaderMap, encoding: Encoding) {
    headers.insert(header::CONTENT_ENCODING, encoding.header_value());
    headers.remove(header::CONTENT_LENGTH);
    ensure_vary_accept_encoding(headers);

    // Per RFC 9110 §8.8.3, strong ETags must be weakened when representation changes.
    if let Some(etag) = headers.get(header::ETAG)
        && let Ok(s) = etag.to_str()
        && !s.starts_with("W/")
        && let Ok(weak) = HeaderValue::from_str(&format!("W/{s}"))
    {
        headers.insert(header::ETAG, weak);
    }
}

/// Appends `Accept-Encoding` to `Vary` without duplicating it.
pub fn ensure_vary_accept_encoding(headers: &mut HeaderMap) {
    if let Some(existing) = headers.get(header::VARY)
        && let Ok(s) = existing.to_str()
    {
        let already = s
            .split(',')
            .any(|v| v.trim().eq_ignore_ascii_case("accept-encoding") || v.trim() == "*");
        if already {
            return;
        }
        if let Ok(merged) = HeaderValue::from_str(&format!("{s}, Accept-Encoding")) {
            headers.insert(header::VARY, merged);
            return;
        }
    }
    headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
}

/// Adapts [`TrackedIncoming`] into a `futures_core::Stream` of byte chunks for `StreamReader`.
struct IncomingByteStream {
    inner: TrackedIncoming,
}

impl Stream for IncomingByteStream {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match Pin::new(&mut self.inner).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        if !data.is_empty() {
                            return Poll::Ready(Some(Ok(data)));
                        }
                        continue;
                    }
                    // Skip trailers frame and poll next.
                    continue;
                }
                Poll::Ready(Some(Err(e))) => {
                    return Poll::Ready(Some(Err(io::Error::other(e))));
                }
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

type BoxedByteStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

/// Streaming compressed HTTP response body (`O(1)` memory) that owns [`TrackedIncoming`]
/// until the encoded stream completes.
pub struct CompressedBody {
    stream: BoxedByteStream,
}

impl CompressedBody {
    pub fn new(body: TrackedIncoming, encoding: Encoding) -> Self {
        let reader = StreamReader::new(IncomingByteStream { inner: body });
        let stream: BoxedByteStream = match encoding {
            Encoding::Zstd => Box::pin(ReaderStream::with_capacity(
                ZstdEncoder::with_quality(reader, Level::Fastest),
                COMPRESSED_CHUNK_SIZE,
            )),
            Encoding::Brotli => Box::pin(ReaderStream::with_capacity(
                BrotliEncoder::with_quality(reader, Level::Fastest),
                COMPRESSED_CHUNK_SIZE,
            )),
            Encoding::Gzip => Box::pin(ReaderStream::with_capacity(
                GzipEncoder::with_quality(reader, Level::Fastest),
                COMPRESSED_CHUNK_SIZE,
            )),
        };
        Self { stream }
    }
}

impl Body for CompressedBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.stream.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_encoding_with_quality_weights() {
        let cfg = CompressionConfig {
            enabled: true,
            min_size_bytes: 1024,
            gzip: true,
            brotli: true,
            zstd: true,
        };

        // Tie preference: zstd > br > gzip
        let hv = HeaderValue::from_static("gzip, deflate, br, zstd");
        assert_eq!(negotiate_encoding(Some(&hv), &cfg), Some(Encoding::Zstd));

        // Quality override: br preferred over zstd
        let hv2 = HeaderValue::from_static("zstd;q=0.5, br;q=0.9, gzip;q=0.8");
        assert_eq!(negotiate_encoding(Some(&hv2), &cfg), Some(Encoding::Brotli));

        // Explicit q=0 disables codec
        let hv3 = HeaderValue::from_static("zstd;q=0, br;q=0, gzip;q=0.5");
        assert_eq!(negotiate_encoding(Some(&hv3), &cfg), Some(Encoding::Gzip));
    }

    #[test]
    fn filters_mime_size_and_existing_encoding() {
        let cfg = CompressionConfig {
            enabled: true,
            min_size_bytes: 512,
            gzip: true,
            brotli: true,
            zstd: true,
        };

        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        hdrs.insert(header::CONTENT_LENGTH, HeaderValue::from_static("2048"));
        assert!(should_compress(&Method::GET, &hdrs, StatusCode::OK, &cfg));
        assert!(!should_compress(&Method::HEAD, &hdrs, StatusCode::OK, &cfg));

        // Too small -> skip
        hdrs.insert(header::CONTENT_LENGTH, HeaderValue::from_static("100"));
        assert!(!should_compress(&Method::GET, &hdrs, StatusCode::OK, &cfg));

        // Already compressed -> skip
        hdrs.insert(header::CONTENT_LENGTH, HeaderValue::from_static("4096"));
        hdrs.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        assert!(!should_compress(&Method::GET, &hdrs, StatusCode::OK, &cfg));

        // Binary image -> skip
        let mut img = HeaderMap::new();
        img.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
        img.insert(header::CONTENT_LENGTH, HeaderValue::from_static("8192"));
        assert!(!should_compress(&Method::GET, &img, StatusCode::OK, &cfg));
    }

    #[test]
    fn weakens_strong_etag_and_sets_vary() {
        let mut hdrs = HeaderMap::new();
        hdrs.insert(header::CONTENT_LENGTH, HeaderValue::from_static("2048"));
        hdrs.insert(header::ETAG, HeaderValue::from_static("\"abc123\""));
        hdrs.insert(header::VARY, HeaderValue::from_static("Origin"));

        apply_compression_headers(&mut hdrs, Encoding::Gzip);
        assert_eq!(hdrs.get(header::CONTENT_ENCODING).unwrap(), "gzip");
        assert!(hdrs.get(header::CONTENT_LENGTH).is_none());
        assert_eq!(hdrs.get(header::ETAG).unwrap(), "W/\"abc123\"");
        assert_eq!(hdrs.get(header::VARY).unwrap(), "Origin, Accept-Encoding");
    }
}
