# Rust Practice Lab (`practice/rework`)

This local branch starts from `develop` and is designed for learning Rust by **rebuilding `dprx` module by module** using the **53 automated tests** as your feedback loop.

- Your main `develop` branch stays completely untouched and clean.
- This branch is **local-only** (not pushed to GitHub): experiment, break things, and retry freely.

---

## Essential Commands

```bash
# Inspect your progress against the exercise starting point
git diff

# Peek at the reference solution for a single file when stuck
git show develop:src/proxy/errors.rs

# Restore a file to the complete develop implementation
git checkout develop -- src/proxy/errors.rs

# Switch back to the full working dprx branch at any time
git checkout develop
```

---

## Progressive Exercises (Easiest to Hardest)

### Exercise 1 · Zero-Allocation HTTP Responses (`src/proxy/errors.rs`) — *pre-stubbed with `todo!()`*
- **Concepts practiced:** `Bytes::from_static`, `HeaderValue::from_static` vs `HeaderValue::from_str`, `StatusCode`, enums (`ProxyBody::Full`).
- **Task:** open `src/proxy/errors.rs` and replace each `todo!()` until the tests pass.
- **Verify:**
  ```bash
  cargo test --test integration routes_by_host_prefix_strip_and_404
  cargo test --test integration max_body_size_rejects_oversized_requests_with_413
  cargo test --test integration rate_limiting_enforces_429_with_retry_after_globally_and_per_route
  cargo test --test integration passive_failover_and_504_timeout_and_503_all_down
  cargo test --test integration gateway_timeout_returns_504
  cargo test --test integration acme_http01_end_to_end_issues_and_serves_live_tls_cert
  ```

### Exercise 2 · Lock-Free Round Robin (`src/balancer/round_robin.rs`)
- **Concepts practiced:** `AtomicUsize`, `fetch_add(..., Ordering::Relaxed)`, `impl LoadBalancer for RoundRobin`, `Selection::untracked`.
- **How to start:** replace the body of `select()` in `src/balancer/round_robin.rs` with `todo!()`.
- **Verify:**
  ```bash
  cargo test --lib balancer::round_robin
  ```

### Exercise 3 · Least Connections and RAII (`src/balancer/least_conn.rs` & `src/balancer/mod.rs`)
- **Concepts practiced:** `Selection::tracked`, `impl Drop for Selection`, rotating tie-breaker, iterators (`enumerate`, `min_by_key`).
- **How to start:** replace `select()` in `src/balancer/least_conn.rs` (and try commenting out `impl Drop for Selection` in `src/balancer/mod.rs` to watch the leak test catch it!).
- **Verify:**
  ```bash
  cargo test --lib balancer::least_conn
  cargo test --lib balancer::tests::tracked_selection
  cargo test --test integration least_connections_routes_around_slow_backend
  ```

### Exercise 4 · Virtual-Host & Prefix Router (`src/router/mod.rs`)
- **Concepts practiced:** `HashMap`, zero-alloc `&str` slices (`strip_port` for IPv4, hostnames, and bracketed IPv6 `[::1]:8080`), `matchit`, and segment boundaries (`/api` ≠ `/apiv2`).
- **How to start:** replace `strip_port` and `match_request` in `src/router/mod.rs`.
- **Verify:**
  ```bash
  cargo test --lib router::tests
  cargo test --test integration routes_by_host_prefix_strip_and_404
  ```

### Exercise 5 · Sharded GCRA Per-IP Rate Limiter (`src/proxy/rate_limit.rs`)
- **Concepts practiced:** `Mutex<HashMap<IpAddr, u64>>`, 64-shard partitioning, saturating arithmetic (`saturating_sub`, `saturating_add`), stale entry eviction, and safe `X-Forwarded-For` extraction.
- **How to start:** replace `check_at()` and `extract_client_ip()` in `src/proxy/rate_limit.rs`.
- **Verify:**
  ```bash
  cargo test --lib proxy::rate_limit
  cargo test --test integration rate_limiting_enforces_429_with_retry_after_globally_and_per_route
  ```

### Exercise 6 · HTTP Headers: RFC 9110, RFC 7239, and `X-Request-Id` (`src/proxy/headers.rs`)
- **Concepts practiced:** borrow checker with mutable `HeaderMap`, `static HeaderName`, avoiding unnecessary `Vec` allocations in `Connection`, `Forwarded`, and `X-Forwarded-For`.
- **How to start:** replace `strip_hop_by_hop()` and `ensure_request_id()` in `src/proxy/headers.rs`.
- **Verify:**
  ```bash
  cargo test --lib proxy::headers
  cargo test --test integration strips_hop_by_hop_and_adds_forwarded_headers
  cargo test --test integration request_id_preserves_and_generates_header
  ```

---

## Final Check After Each Exercise

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
