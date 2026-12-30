//! Pooled keep-alive HTTP/1.1 upstream client built on `hyper-util`, with
//! streaming request body limiting (`LimitedIncoming`) and hot-reloadable `[pool]` support.

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use arc_swap::ArcSwap;
use bytes::Bytes;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};

use crate::config::PoolConfig;

/// Error produced by [`LimitedIncoming`] when either Hyper fails or `max_body_size` is exceeded.
#[derive(Debug)]
pub enum BodyLimitError {
    Hyper(hyper::Error),
    LimitExceeded,
}

impl fmt::Display for BodyLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hyper(e) => write!(f, "{e}"),
            Self::LimitExceeded => f.write_str("request body exceeded max_body_size"),
        }
    }
}

impl std::error::Error for BodyLimitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Hyper(e) => Some(e),
            Self::LimitExceeded => None,
        }
    }
}

/// Zero-allocation streaming request body wrapper that enforces `max_body_size`
/// (including chunked requests without `Content-Length`) and also represents an
/// empty body for cross-backend idempotent retries without boxing.
pub struct LimitedIncoming {
    inner: Option<Incoming>,
    remaining: u64,
}

impl LimitedIncoming {
    #[inline]
    pub fn new(inner: Incoming, max_body_size: Option<u64>) -> Self {
        Self {
            inner: Some(inner),
            remaining: max_body_size.unwrap_or(u64::MAX),
        }
    }

    #[inline]
    pub fn empty() -> Self {
        Self {
            inner: None,
            remaining: 0,
        }
    }
}

impl Body for LimitedIncoming {
    type Data = Bytes;
    type Error = BodyLimitError;

    #[inline]
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let Some(inner) = self.inner.as_mut() else {
            return Poll::Ready(None);
        };
        match Pin::new(inner).poll_frame(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(BodyLimitError::Hyper(e)))),
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    let len = data.len() as u64;
                    if len > self.remaining {
                        return Poll::Ready(Some(Err(BodyLimitError::LimitExceeded)));
                    }
                    self.remaining -= len;
                }
                Poll::Ready(Some(Ok(frame)))
            }
        }
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        match &self.inner {
            Some(inner) => inner.is_end_stream(),
            None => true,
        }
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        match &self.inner {
            Some(inner) => inner.size_hint(),
            None => SizeHint::with_exact(0),
        }
    }
}

pub type ProxyClient = Client<HttpConnector, LimitedIncoming>;

/// Lock-free holder allowing `[pool]` settings to hot-reload on `SIGHUP` in both
/// `multi-thread` and `thread-per-core` runtimes with a single `u64` check on the hot path.
pub struct ReloadableClient {
    inner: ArcSwap<VersionedClient>,
}

struct VersionedClient {
    generation: u64,
    client: ProxyClient,
}

impl ReloadableClient {
    pub fn new(pool: &PoolConfig, generation: u64) -> Arc<Self> {
        Arc::new(Self {
            inner: ArcSwap::from_pointee(VersionedClient {
                generation,
                client: build_client(pool),
            }),
        })
    }

    /// Returns the active [`ProxyClient`], rebuilding it only if `[pool]` changed on `SIGHUP`.
    #[inline]
    pub fn get(&self, expected_gen: u64, pool: &PoolConfig) -> ProxyClient {
        let current = self.inner.load();
        if current.generation == expected_gen {
            return current.client.clone();
        }
        let fresh = build_client(pool);
        self.inner.store(Arc::new(VersionedClient {
            generation: expected_gen,
            client: fresh.clone(),
        }));
        fresh
    }
}

/// Builds a keep-alive pooled Hyper 1.x HTTP client.
///
/// NOTE: `pool_timer(TokioTimer::new())` is mandatory in Hyper 1.x whenever
/// `pool_idle_timeout` is configured; omitting it causes a runtime panic.
pub fn build_client(pool: &PoolConfig) -> ProxyClient {
    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    connector.set_keepalive(Some(Duration::from_secs(60)));
    connector.set_connect_timeout(Some(Duration::from_millis(pool.connect_timeout_ms)));
    connector.enforce_http(true);

    let mut builder = Client::builder(TokioExecutor::new());
    builder
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(Duration::from_secs(pool.idle_timeout_secs))
        .pool_max_idle_per_host(pool.max_idle_per_host)
        .http1_title_case_headers(false)
        .http1_writev(true)
        .retry_canceled_requests(true);

    if let Some(buf_size) = pool.read_buffer_bytes {
        builder.http1_read_buf_exact_size(buf_size);
    }

    builder.build(connector)
}
