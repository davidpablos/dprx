# ADR 0002: Streaming HTTP Pipeline with `Either<TrackedIncoming, Full<Bytes>>`

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

A production reverse proxy must forward arbitrarily large request and response bodies (from 128 B to multiple GB) without exhausting RAM and without adding per-request heap allocations on the hot path.

In Hyper 1.x, service handlers often return `http_body_util::combinators::BoxBody<Bytes, E>`, which introduces a heap allocation (`Box::pin`) and dynamic dispatch on every response.

## Decision

1. **Direct streaming of `hyper::body::Incoming`:** request and response bodies are never `.collect()`ed in memory. Hyper propagates backpressure end-to-end between client and upstream.
2. **Static body type without `Box`:**
   ```rust
   pub type ProxyBody = Either<TrackedIncoming, Full<Bytes>>;
   ```
   - `Either::Left(TrackedIncoming)` wraps the upstream stream together with its RAII `Selection` guard with zero heap allocation.
   - `Either::Right(Full<Bytes>)` is used for locally synthesized error responses (`404`, `502`, `503`, `504`).
3. **Pre-parsed `Authority`:** each `Backend` parses its `http::uri::Authority` once when configuration loads; the hot path only clones a cheap `Bytes`-backed handle.

## Alternatives Considered

- **Buffering full bodies in memory:** simpler, but vulnerable to memory DoS (`O(body_size)` instead of `O(1)`).
- **`BoxBody<Bytes, hyper::Error>`:** ergonomic, but adds a heap allocation and vtable dispatch on every proxied response.

## Consequences

- **Positive:** `O(1)` memory footprint per in-flight connection, lower allocator pressure, and accurate `least_connections` accounting until the very last byte of the stream is delivered.
- **Negative:** `ProxyBody` requires a unified error type (`hyper::Error`).
