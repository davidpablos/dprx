//! Virtual-host and radix-tree (`matchit`) HTTP request router.
//!
//! Each configured host gets its own `matchit::Router<CompiledRoute>`, while routes
//! without a `host` live in `default_router`. Path prefixes respect segment boundaries
//! by inserting both `prefix` and `prefix/{*rest}` so `/api` matches `/api` and
//! `/api/users`, never `/apiv2`.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use matchit::Router as MatchitRouter;

use crate::balancer::LoadBalancer;
use crate::config::reload::UpstreamEntry;
use crate::config::{RouteConfig, normalize_prefix};
use crate::metrics::UpstreamMetrics;
use crate::proxy::rate_limit::IpRateLimiter;

/// Pre-compiled route target stored inside `matchit` nodes.
#[derive(Clone)]
pub struct CompiledRoute {
    pub upstream: Arc<dyn LoadBalancer>,
    pub upstream_name: Arc<str>,
    pub upstream_metrics: Arc<UpstreamMetrics>,
    pub rate_limiter: Option<Arc<IpRateLimiter>>,
    pub prefix: String,
    pub strip_prefix: bool,
    pub preserve_host: bool,
}

/// Immutable routing table rebuilt only during startup or `SIGHUP` hot reload.
pub struct Router {
    host_routers: HashMap<String, MatchitRouter<CompiledRoute>>,
    default_router: MatchitRouter<CompiledRoute>,
}

impl Router {
    pub fn from_config(
        routes: &[RouteConfig],
        upstreams: &HashMap<String, UpstreamEntry>,
    ) -> Result<Self> {
        let mut host_routers: HashMap<String, MatchitRouter<CompiledRoute>> = HashMap::new();
        let mut default_router = MatchitRouter::new();

        for route in routes {
            let entry = upstreams
                .get(&route.upstream)
                .with_context(|| format!("unknown upstream '{}'", route.upstream))?;

            let prefix = normalize_prefix(&route.path_prefix);
            let rate_limiter = route.rate_limit.as_ref().map(IpRateLimiter::from_config);
            let compiled = CompiledRoute {
                upstream: Arc::clone(&entry.balancer),
                upstream_name: Arc::from(route.upstream.as_str()),
                upstream_metrics: Arc::clone(&entry.metrics),
                rate_limiter,
                prefix: prefix.clone(),
                strip_prefix: route.strip_prefix,
                preserve_host: route.preserve_host,
            };

            let target_router = match &route.host {
                Some(host) => host_routers.entry(host.to_ascii_lowercase()).or_default(),
                None => &mut default_router,
            };

            insert_prefix(target_router, &prefix, compiled)
                .with_context(|| format!("failed to insert route prefix '{prefix}'"))?;
        }

        Ok(Self {
            host_routers,
            default_router,
        })
    }

    /// Returns `true` when at least one route restricts matching to a specific `Host` header.
    ///
    /// Checked on the hot path so proxies without virtual hosts can skip cloning or
    /// parsing the incoming `Host` header entirely.
    #[inline]
    pub fn has_host_routes(&self) -> bool {
        !self.host_routers.is_empty()
    }

    #[inline]
    pub fn match_request(&self, host_header: Option<&str>, path: &str) -> Option<&CompiledRoute> {
        if !self.host_routers.is_empty()
            && let Some(raw_host) = host_header
        {
            let host = strip_port(raw_host);
            if let Some(router) = self.host_routers.get(host)
                && let Ok(matched) = router.at(path)
            {
                return Some(matched.value);
            }
            if host.bytes().any(|b| b.is_ascii_uppercase()) {
                let lower = host.to_ascii_lowercase();
                if let Some(router) = self.host_routers.get(&lower)
                    && let Ok(matched) = router.at(path)
                {
                    return Some(matched.value);
                }
            }
        }

        self.default_router.at(path).ok().map(|m| m.value)
    }
}

fn insert_prefix(
    router: &mut MatchitRouter<CompiledRoute>,
    prefix: &str,
    route: CompiledRoute,
) -> Result<(), matchit::InsertError> {
    if prefix == "/" {
        router.insert("/", route.clone())?;
        router.insert("/{*rest}", route)?;
    } else {
        router.insert(prefix, route.clone())?;
        router.insert(format!("{prefix}/{{*rest}}"), route)?;
    }
    Ok(())
}

/// Strips an optional `:port` from an HTTP `Host` header value without heap allocation.
/// Handles bracketed IPv6 literals such as `[::1]:8080`.
#[inline]
pub fn strip_port(host: &str) -> &str {
    if let Some(after_bracket) = host.strip_prefix('[') {
        if let Some(end) = after_bracket.find(']') {
            return &host[..=end + 1];
        }
        return host;
    }
    match host.rfind(':') {
        Some(idx) => &host[..idx],
        None => host,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::balancer::build_balancer;
    use crate::config::{Algorithm, TargetConfig, UpstreamConfig};

    fn test_upstreams() -> HashMap<String, UpstreamEntry> {
        let make = |name: &str, addr: &str| {
            let cfg = UpstreamConfig {
                name: name.into(),
                algorithm: Algorithm::RoundRobin,
                targets: vec![TargetConfig {
                    address: addr.into(),
                    weight: 1,
                }],
                health_check: None,
                passive_max_fails: 3,
                passive_fail_timeout_secs: 10,
            };
            UpstreamEntry {
                balancer: build_balancer(&cfg).expect("lb"),
                metrics: UpstreamMetrics::new(),
            }
        };
        let mut map = HashMap::new();
        map.insert("api".into(), make("api", "127.0.0.1:9001"));
        map.insert("web".into(), make("web", "127.0.0.1:9002"));
        map
    }

    #[test]
    fn respects_prefix_boundaries_and_host_routing() {
        let upstreams = test_upstreams();
        let routes = vec![
            RouteConfig {
                host: Some("api.local".into()),
                path_prefix: "/v1".into(),
                upstream: "api".into(),
                strip_prefix: true,
                preserve_host: false,
                rate_limit: None,
            },
            RouteConfig {
                host: None,
                path_prefix: "/api".into(),
                upstream: "api".into(),
                strip_prefix: false,
                preserve_host: false,
                rate_limit: None,
            },
            RouteConfig {
                host: None,
                path_prefix: "/".into(),
                upstream: "web".into(),
                strip_prefix: false,
                preserve_host: false,
                rate_limit: None,
            },
        ];

        let router = Router::from_config(&routes, &upstreams).expect("router");
        assert!(router.has_host_routes());

        assert_eq!(
            router
                .match_request(Some("API.LOCAL:8080"), "/v1/users")
                .expect("match")
                .upstream
                .backends()[0]
                .address,
            "127.0.0.1:9001"
        );
        assert_eq!(
            router
                .match_request(None, "/api")
                .expect("match")
                .upstream
                .backends()[0]
                .address,
            "127.0.0.1:9001"
        );
        assert_eq!(
            router
                .match_request(None, "/api/orders")
                .expect("match")
                .upstream
                .backends()[0]
                .address,
            "127.0.0.1:9001"
        );
        // `/apiv2` must NOT match `/api`; falls through to `/`
        assert_eq!(
            router
                .match_request(None, "/apiv2")
                .expect("match")
                .upstream
                .backends()[0]
                .address,
            "127.0.0.1:9002"
        );
    }

    #[test]
    fn strip_port_handles_ipv4_domain_and_ipv6() {
        assert_eq!(strip_port("example.com:8080"), "example.com");
        assert_eq!(strip_port("example.com"), "example.com");
        assert_eq!(strip_port("[::1]:8080"), "[::1]");
        assert_eq!(strip_port("[::1]"), "[::1]");
    }
}
