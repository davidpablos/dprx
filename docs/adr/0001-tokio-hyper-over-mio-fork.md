# ADR 0001: Replace `mio` + `nix::fork()` with `tokio` + `hyper` 1.x

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

The first version of `dprx` (commit `c01071d`) literally mimicked Nginx's 2004 multi-process model using `mio` (`EPOLLET`), `nix::unistd::fork()`, and `socket2::set_reuse_address(true)`.

An audit of that codebase uncovered severe structural issues:
1. **`unsafe { fork() }` hazards:** in C, `fork()` isolated memory crashes (segfaults). In memory-safe Rust it brings no such benefit and instead introduces real deadlock risks if any dependency spawned threads prior to `fork()`.
2. **Thundering herd and FD leaks:** all children shared a single listening socket without `SO_REUSEPORT`, with `listen(128)`, an unnecessary `try_clone()`, no `waitpid()` (zombie processes), and no signal handling.
3. **Protocol and I/O bugs in `mio`:** single 512-byte reads in edge-triggered mode, `write_all(...).ok()` on non-blocking sockets, `Token` collisions after 1024 connections, no HTTP keep-alive, synchronous `println!` on the hot path, and multiple `.unwrap()` calls.

## Decision

Demolish `src/process/*` completely and rebuild `dprx` on:
- **`tokio`** as the asynchronous runtime (which uses `mio` internally).
- **`hyper` 1.x** + **`hyper-util`** for HTTP/1.1 serving with keep-alive, upgrades (`101 Switching Protocols`), and upstream connection pooling.
- **`socket2`** for IPv4/IPv6 listeners with `SO_REUSEADDR`, `SO_REUSEPORT`, configurable `backlog` (4096 default), and `TCP_NODELAY`.

## Alternatives Considered

- **Fixing the `mio` implementation:** would require reimplementing a complete HTTP/1.1 parser (chunked encoding, request smuggling defenses), backpressure, connection pools, timeouts, and async DNS. Disproportionate effort and high bug risk.
- **Using `pingora` (Cloudflare):** a complete proxy framework out of the box. Saves code, but hides the core building blocks `dprx` aims to implement and teach (routing, load balancing, RFC header handling, hot reload, graceful shutdown).
- **Using `monoio` / `compio` (`io_uring`):** higher theoretical ceiling on modern Linux, but a less mature HTTP/1.1 ecosystem than Hyper 1.x and higher maintenance friction.

## Consequences

- **Positive:** battle-tested protocol safety, real HTTP keep-alive and backpressured streaming, clean path to HTTP/2 and TLS (`tokio-rustls`), and idiomatic safe Rust (no `unsafe`).
- **Negative:** slightly more compile-time dependencies than raw `mio`; mitigated with an aggressive release profile (`lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = "symbols"`).
