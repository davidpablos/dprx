//! Declarative TOML configuration schema and semantic validation.

pub mod reload;

use std::collections::HashSet;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::ValueEnum;
use http::uri::Authority;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const LETS_ENCRYPT_PRODUCTION_DIRECTORY: &str =
    "https://acme-v02.api.letsencrypt.org/directory";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read configuration file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse TOML configuration: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid configuration: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    pub server: ServerConfig,
    #[serde(default)]
    pub tls: Option<TlsConfig>,
    #[serde(default)]
    pub compression: CompressionConfig,
    #[serde(default)]
    pub pool: PoolConfig,
    pub upstreams: Vec<UpstreamConfig>,
    pub routes: Vec<RouteConfig>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeMode {
    #[default]
    MultiThread,
    ThreadPerCore,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerConfig {
    #[serde(default)]
    pub listen: Vec<SocketAddr>,
    #[serde(default)]
    pub workers: Option<usize>,
    #[serde(default)]
    pub runtime: RuntimeMode,
    #[serde(default = "default_backlog")]
    pub backlog: u32,
    #[serde(default = "default_shutdown_timeout_secs")]
    pub shutdown_timeout_secs: u64,
    #[serde(default = "default_header_read_timeout_secs")]
    pub header_read_timeout_secs: u64,
    #[serde(default)]
    pub metrics_listen: Option<SocketAddr>,
    #[serde(default = "default_true")]
    pub add_forwarded_headers: bool,
    /// Optional global admission cap on concurrent open client connections.
    #[serde(default)]
    pub max_connections: Option<usize>,
    /// Optional maximum incoming request body size in bytes (`413 Payload Too Large` on overflow).
    #[serde(default)]
    pub max_body_size: Option<u64>,
    /// Inject or preserve `X-Request-Id` on every proxied request and response.
    #[serde(default)]
    pub request_id: bool,
    /// Emit structured per-request access logs via `tracing` (`target = "dprx::access"`).
    /// Disabled by default for zero hot-path logging overhead.
    #[serde(default)]
    pub access_log: bool,
    /// Optional global per-IP rate limiter (GCRA).
    #[serde(default)]
    pub rate_limit: Option<RateLimitConfig>,
    /// When `true`, plain HTTP requests (except `/.well-known/acme-challenge/*`) receive
    /// a `308 Permanent Redirect` to `https://`.
    #[serde(default)]
    pub redirect_http_to_https: bool,
    /// Optional HTTPS port included in `redirect_http_to_https` Location URLs (omit for default 443).
    #[serde(default)]
    pub https_redirect_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct RateLimitConfig {
    /// Sustained requests per second permitted per client IP.
    pub requests_per_second: f64,
    /// Maximum burst size permitted before returning `429 Too Many Requests`.
    pub burst: u32,
    /// Upper bound on tracked distinct client IPs to prevent unbounded memory growth.
    #[serde(default = "default_max_tracked_ips")]
    pub max_tracked_ips: usize,
    /// If `true`, extracts the leftmost IP from `X-Forwarded-For` when present.
    /// Leave `false` when `dprx` faces the public internet directly so clients cannot spoof IPs.
    #[serde(default)]
    pub trust_forwarded_for: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct CompressionConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_compression_min_size")]
    pub min_size_bytes: u64,
    #[serde(default = "default_true")]
    pub gzip: bool,
    #[serde(default = "default_true")]
    pub brotli: bool,
    #[serde(default = "default_true")]
    pub zstd: bool,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_size_bytes: default_compression_min_size(),
            gzip: true,
            brotli: true,
            zstd: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TlsConfig {
    pub listen: Vec<SocketAddr>,
    /// Optional default fallback certificate PEM path (backward compatible with single-cert configs).
    #[serde(default)]
    pub cert_path: Option<PathBuf>,
    /// Optional default fallback private key PEM path.
    #[serde(default)]
    pub key_path: Option<PathBuf>,
    /// Optional list of domain-specific certificates resolved via TLS SNI (supports `*.example.com`).
    #[serde(default)]
    pub certificates: Vec<TlsCertificateConfig>,
    /// Optional automatic ACME (Let's Encrypt) certificate provisioning via HTTP-01.
    #[serde(default)]
    pub acme: Option<AcmeConfig>,
    #[serde(default = "default_alpn_protocols")]
    pub alpn_protocols: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TlsCertificateConfig {
    /// Exact hostnames (e.g. `"api.example.com"`) or single-label wildcards (`"*.example.com"`).
    pub domains: Vec<String>,
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AcmeConfig {
    /// Domain names to obtain and auto-renew via ACME HTTP-01.
    pub domains: Vec<String>,
    /// Contact email registered with the ACME CA (e.g. `"ops@example.com"`).
    pub email: String,
    /// ACME v2 directory URL (defaults to Let's Encrypt production).
    #[serde(default = "default_acme_directory")]
    pub directory_url: String,
    /// Persistent directory for ACME account keys and issued certificates.
    #[serde(default = "default_acme_cache_dir")]
    pub cache_dir: PathBuf,
    /// Renew certificates when fewer than this many days remain before expiry.
    #[serde(default = "default_acme_renew_before_days")]
    pub renew_before_days: u64,
    /// How often (in seconds) the background renewal task checks certificate expiry.
    #[serde(default = "default_acme_check_interval_secs")]
    pub check_interval_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PoolConfig {
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    #[serde(default = "default_max_idle_per_host")]
    pub max_idle_per_host: usize,
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    #[serde(default = "default_request_timeout_ms")]
    pub request_timeout_ms: u64,
    /// Optional exact HTTP/1.1 read buffer size (bytes) on upstream connections.
    /// Raising this (e.g. `65536`) reduces read syscalls for larger payloads.
    #[serde(default = "default_read_buffer_bytes")]
    pub read_buffer_bytes: Option<usize>,
    /// Maximum cross-backend failover retries for idempotent empty-body requests
    /// (`GET`, `HEAD`, `OPTIONS`) when an upstream pool has multiple targets.
    #[serde(default = "default_max_retries")]
    pub max_retries: usize,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            idle_timeout_secs: default_idle_timeout_secs(),
            max_idle_per_host: default_max_idle_per_host(),
            connect_timeout_ms: default_connect_timeout_ms(),
            request_timeout_ms: default_request_timeout_ms(),
            read_buffer_bytes: default_read_buffer_bytes(),
            max_retries: default_max_retries(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UpstreamConfig {
    pub name: String,
    #[serde(default)]
    pub algorithm: Algorithm,
    pub targets: Vec<TargetConfig>,
    #[serde(default)]
    pub health_check: Option<HealthCheckConfig>,
    #[serde(default = "default_passive_max_fails")]
    pub passive_max_fails: u32,
    #[serde(default = "default_passive_fail_timeout_secs")]
    pub passive_fail_timeout_secs: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Algorithm {
    #[default]
    RoundRobin,
    WeightedRoundRobin,
    LeastConnections,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TargetConfig {
    pub address: String,
    #[serde(default = "default_weight")]
    pub weight: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HealthCheckConfig {
    pub path: String,
    #[serde(default = "default_hc_interval_secs")]
    pub interval_secs: u64,
    #[serde(default = "default_hc_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_hc_threshold")]
    pub unhealthy_threshold: u32,
    #[serde(default = "default_hc_threshold")]
    pub healthy_threshold: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RouteConfig {
    #[serde(default)]
    pub host: Option<String>,
    pub path_prefix: String,
    pub upstream: String,
    #[serde(default)]
    pub strip_prefix: bool,
    #[serde(default)]
    pub preserve_host: bool,
    /// Optional per-route per-IP rate limiter overriding or complementing `server.rate_limit`.
    #[serde(default)]
    pub rate_limit: Option<RateLimitConfig>,
}

fn default_backlog() -> u32 {
    4096
}
fn default_shutdown_timeout_secs() -> u64 {
    30
}
fn default_header_read_timeout_secs() -> u64 {
    15
}
fn default_true() -> bool {
    true
}
fn default_max_tracked_ips() -> usize {
    65_536
}
fn default_compression_min_size() -> u64 {
    1024
}
fn default_alpn_protocols() -> Vec<String> {
    vec!["h2".to_string(), "http/1.1".to_string()]
}
fn default_acme_directory() -> String {
    LETS_ENCRYPT_PRODUCTION_DIRECTORY.to_string()
}
fn default_acme_cache_dir() -> PathBuf {
    PathBuf::from(".dprx-acme")
}
fn default_acme_renew_before_days() -> u64 {
    30
}
fn default_acme_check_interval_secs() -> u64 {
    12 * 60 * 60
}
fn default_idle_timeout_secs() -> u64 {
    90
}
fn default_max_idle_per_host() -> usize {
    256
}
fn default_connect_timeout_ms() -> u64 {
    3000
}
fn default_request_timeout_ms() -> u64 {
    30000
}
fn default_read_buffer_bytes() -> Option<usize> {
    Some(64 * 1024)
}
fn default_max_retries() -> usize {
    1
}
fn default_passive_max_fails() -> u32 {
    3
}
fn default_passive_fail_timeout_secs() -> u64 {
    10
}
fn default_weight() -> u32 {
    1
}
fn default_hc_interval_secs() -> u64 {
    5
}
fn default_hc_timeout_ms() -> u64 {
    1000
}
fn default_hc_threshold() -> u32 {
    2
}

fn validate_rate_limit(rl: &RateLimitConfig, context: &str) -> Result<(), ConfigError> {
    if !rl.requests_per_second.is_finite() || rl.requests_per_second <= 0.0 {
        return Err(ConfigError::Validation(format!(
            "{context}.requests_per_second must be a finite number > 0"
        )));
    }
    if rl.burst == 0 {
        return Err(ConfigError::Validation(format!(
            "{context}.burst must be >= 1"
        )));
    }
    if rl.max_tracked_ips < 64 {
        return Err(ConfigError::Validation(format!(
            "{context}.max_tracked_ips must be >= 64"
        )));
    }
    Ok(())
}

impl Config {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let content = fs::read_to_string(path)?;
        Self::from_toml_str(&content)
    }

    pub fn from_toml_str(content: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(content)?;
        Ok(cfg)
    }

    pub fn effective_workers(&self) -> usize {
        self.server.workers.unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        })
    }

    pub fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.pool.request_timeout_ms)
    }

    pub fn connect_timeout(&self) -> Duration {
        Duration::from_millis(self.pool.connect_timeout_ms)
    }

    pub fn shutdown_timeout(&self) -> Duration {
        Duration::from_secs(self.server.shutdown_timeout_secs)
    }

    pub fn header_read_timeout(&self) -> Duration {
        Duration::from_secs(self.server.header_read_timeout_secs)
    }

    pub fn total_listeners(&self) -> usize {
        self.server.listen.len() + self.tls.as_ref().map_or(0, |t| t.listen.len())
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.total_listeners() == 0 {
            return Err(ConfigError::Validation(
                "at least one HTTP (server.listen) or HTTPS (tls.listen) address must be configured"
                    .into(),
            ));
        }

        if let Some(workers) = self.server.workers
            && workers == 0
        {
            return Err(ConfigError::Validation(
                "server.workers must be greater than 0".into(),
            ));
        }

        if self.server.backlog == 0 {
            return Err(ConfigError::Validation(
                "server.backlog must be greater than 0".into(),
            ));
        }

        if let Some(max_conns) = self.server.max_connections
            && max_conns == 0
        {
            return Err(ConfigError::Validation(
                "server.max_connections must be greater than 0".into(),
            ));
        }

        if let Some(max_body) = self.server.max_body_size
            && max_body == 0
        {
            return Err(ConfigError::Validation(
                "server.max_body_size must be greater than 0".into(),
            ));
        }

        if let Some(rl) = &self.server.rate_limit {
            validate_rate_limit(rl, "server.rate_limit")?;
        }

        if self.compression.enabled
            && !self.compression.gzip
            && !self.compression.brotli
            && !self.compression.zstd
        {
            return Err(ConfigError::Validation(
                "compression.enabled is true but all codecs (gzip, brotli, zstd) are disabled"
                    .into(),
            ));
        }

        if let Some(tls) = &self.tls {
            if tls.listen.is_empty() {
                return Err(ConfigError::Validation(
                    "tls.listen must contain at least one address when [tls] is set".into(),
                ));
            }
            match (&tls.cert_path, &tls.key_path) {
                (Some(cert), Some(key)) => {
                    if !cert.exists() {
                        return Err(ConfigError::Validation(format!(
                            "tls.cert_path '{}' does not exist",
                            cert.display()
                        )));
                    }
                    if !key.exists() {
                        return Err(ConfigError::Validation(format!(
                            "tls.key_path '{}' does not exist",
                            key.display()
                        )));
                    }
                }
                (None, None) => {}
                _ => {
                    return Err(ConfigError::Validation(
                        "tls.cert_path and tls.key_path must both be set or both omitted".into(),
                    ));
                }
            }

            for (idx, cert) in tls.certificates.iter().enumerate() {
                if cert.domains.is_empty() {
                    return Err(ConfigError::Validation(format!(
                        "tls.certificates[{idx}].domains must not be empty"
                    )));
                }
                for domain in &cert.domains {
                    let trimmed = domain.trim();
                    if trimmed.is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "tls.certificates[{idx}].domains contains an empty entry"
                        )));
                    }
                }
                if !cert.cert_path.exists() {
                    return Err(ConfigError::Validation(format!(
                        "tls.certificates[{idx}].cert_path '{}' does not exist",
                        cert.cert_path.display()
                    )));
                }
                if !cert.key_path.exists() {
                    return Err(ConfigError::Validation(format!(
                        "tls.certificates[{idx}].key_path '{}' does not exist",
                        cert.key_path.display()
                    )));
                }
            }

            if let Some(acme) = &tls.acme {
                if acme.domains.is_empty() {
                    return Err(ConfigError::Validation(
                        "tls.acme.domains must contain at least one domain".into(),
                    ));
                }
                for domain in &acme.domains {
                    let trimmed = domain.trim();
                    if trimmed.is_empty() {
                        return Err(ConfigError::Validation(
                            "tls.acme.domains contains an empty domain".into(),
                        ));
                    }
                    if trimmed.starts_with("*.") {
                        return Err(ConfigError::Validation(format!(
                            "tls.acme.domains entry '{trimmed}' cannot be a wildcard with HTTP-01 challenge"
                        )));
                    }
                }
                if acme.email.trim().is_empty() {
                    return Err(ConfigError::Validation(
                        "tls.acme.email must not be empty".into(),
                    ));
                }
                if !acme.directory_url.starts_with("https://")
                    && !acme.directory_url.starts_with("http://")
                {
                    return Err(ConfigError::Validation(
                        "tls.acme.directory_url must start with 'https://' or 'http://'".into(),
                    ));
                }
                if acme.check_interval_secs == 0 {
                    return Err(ConfigError::Validation(
                        "tls.acme.check_interval_secs must be > 0".into(),
                    ));
                }
                if self.server.listen.is_empty() {
                    return Err(ConfigError::Validation(
                        "tls.acme requires at least one HTTP listener in server.listen to serve HTTP-01 challenges"
                            .into(),
                    ));
                }
            }

            let has_default = tls.cert_path.is_some();
            let has_sni = !tls.certificates.is_empty();
            let has_acme = tls.acme.is_some();
            if !has_default && !has_sni && !has_acme {
                return Err(ConfigError::Validation(
                    "[tls] requires cert_path/key_path, [[tls.certificates]], or [tls.acme]".into(),
                ));
            }

            for proto in &tls.alpn_protocols {
                if proto != "h2" && proto != "http/1.1" {
                    return Err(ConfigError::Validation(format!(
                        "unsupported tls.alpn_protocols entry '{proto}' (expected 'h2' or 'http/1.1')"
                    )));
                }
            }
        }

        if self.pool.connect_timeout_ms == 0 || self.pool.request_timeout_ms == 0 {
            return Err(ConfigError::Validation(
                "pool timeouts must be greater than 0".into(),
            ));
        }

        if let Some(buf) = self.pool.read_buffer_bytes
            && buf < 1024
        {
            return Err(ConfigError::Validation(
                "pool.read_buffer_bytes must be at least 1024 bytes".into(),
            ));
        }

        if self.upstreams.is_empty() {
            return Err(ConfigError::Validation(
                "at least one upstream must be defined".into(),
            ));
        }

        let mut upstream_names = HashSet::new();
        for upstream in &self.upstreams {
            if upstream.name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "upstream.name cannot be empty".into(),
                ));
            }
            if !upstream_names.insert(upstream.name.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate upstream name '{}'",
                    upstream.name
                )));
            }
            if upstream.targets.is_empty() {
                return Err(ConfigError::Validation(format!(
                    "upstream '{}' must define at least one target",
                    upstream.name
                )));
            }
            for target in &upstream.targets {
                if target.weight == 0 {
                    return Err(ConfigError::Validation(format!(
                        "upstream '{}' target '{}' weight must be >= 1",
                        upstream.name, target.address
                    )));
                }
                if target.address.parse::<Authority>().is_err() {
                    return Err(ConfigError::Validation(format!(
                        "upstream '{}' target '{}' is not a valid host[:port] authority",
                        upstream.name, target.address
                    )));
                }
            }
            if let Some(hc) = &upstream.health_check {
                if !hc.path.starts_with('/') {
                    return Err(ConfigError::Validation(format!(
                        "upstream '{}' health_check.path '{}' must start with '/'",
                        upstream.name, hc.path
                    )));
                }
                if hc.interval_secs == 0 || hc.timeout_ms == 0 {
                    return Err(ConfigError::Validation(format!(
                        "upstream '{}' health_check interval and timeout must be > 0",
                        upstream.name
                    )));
                }
                if hc.unhealthy_threshold == 0 || hc.healthy_threshold == 0 {
                    return Err(ConfigError::Validation(format!(
                        "upstream '{}' health_check thresholds must be > 0",
                        upstream.name
                    )));
                }
            }
        }

        if self.routes.is_empty() {
            return Err(ConfigError::Validation(
                "at least one route must be defined".into(),
            ));
        }

        let mut seen_routes = HashSet::new();
        for route in &self.routes {
            if !route.path_prefix.starts_with('/') {
                return Err(ConfigError::Validation(format!(
                    "route path_prefix '{}' must start with '/'",
                    route.path_prefix
                )));
            }
            if !upstream_names.contains(route.upstream.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "route '{}' references unknown upstream '{}'",
                    route.path_prefix, route.upstream
                )));
            }
            if let Some(rl) = &route.rate_limit {
                validate_rate_limit(rl, &format!("route '{}'.rate_limit", route.path_prefix))?;
            }
            let normalized_host = route.host.as_deref().map(|h| h.to_ascii_lowercase());
            let normalized_prefix = normalize_prefix(&route.path_prefix);
            if !seen_routes.insert((normalized_host, normalized_prefix)) {
                return Err(ConfigError::Validation(format!(
                    "duplicate route for host={:?} path_prefix='{}'",
                    route.host, route.path_prefix
                )));
            }
        }

        Ok(())
    }
}

pub fn normalize_prefix(prefix: &str) -> String {
    if prefix == "/" {
        "/".to_string()
    } else {
        prefix.trim_end_matches('/').to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_toml() -> &'static str {
        r#"
[server]
listen = ["127.0.0.1:8080"]

[[upstreams]]
name = "backend"
targets = [{ address = "127.0.0.1:9001" }]

[[routes]]
path_prefix = "/"
upstream = "backend"
"#
    }

    #[test]
    fn valid_minimal_config_parses_and_validates() {
        let cfg = Config::from_toml_str(minimal_toml()).expect("should parse");
        cfg.validate().expect("should validate");
        assert_eq!(cfg.server.backlog, 4096);
        assert_eq!(cfg.server.runtime, RuntimeMode::MultiThread);
        assert!(cfg.server.add_forwarded_headers);
        assert!(!cfg.compression.enabled);
        assert_eq!(cfg.pool.read_buffer_bytes, Some(64 * 1024));
        assert_eq!(cfg.pool.max_retries, 1);
        assert_eq!(cfg.upstreams[0].algorithm, Algorithm::RoundRobin);
    }

    #[test]
    fn unknown_upstream_reference_fails() {
        let toml = r#"
[server]
listen = ["127.0.0.1:8080"]

[[upstreams]]
name = "backend"
targets = [{ address = "127.0.0.1:9001" }]

[[routes]]
path_prefix = "/"
upstream = "missing"
"#;
        let cfg = Config::from_toml_str(toml).expect("should parse");
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("unknown upstream 'missing'"));
    }

    #[test]
    fn zero_weight_fails_validation() {
        let toml = r#"
[server]
listen = ["127.0.0.1:8080"]

[[upstreams]]
name = "backend"
targets = [{ address = "127.0.0.1:9001", weight = 0 }]

[[routes]]
path_prefix = "/"
upstream = "backend"
"#;
        let cfg = Config::from_toml_str(toml).expect("should parse");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn invalid_authority_fails_validation() {
        let toml = r#"
[server]
listen = ["127.0.0.1:8080"]

[[upstreams]]
name = "backend"
targets = [{ address = "http://127.0.0.1:9001/path" }]

[[routes]]
path_prefix = "/"
upstream = "backend"
"#;
        let cfg = Config::from_toml_str(toml).expect("should parse");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn duplicate_route_fails_validation() {
        let toml = r#"
[server]
listen = ["127.0.0.1:8080"]

[[upstreams]]
name = "backend"
targets = [{ address = "127.0.0.1:9001" }]

[[routes]]
host = "Example.COM"
path_prefix = "/api/"
upstream = "backend"

[[routes]]
host = "example.com"
path_prefix = "/api"
upstream = "backend"
"#;
        let cfg = Config::from_toml_str(toml).expect("should parse");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn invalid_limits_and_missing_tls_files_fail_validation() {
        let bad_conns = r#"
[server]
listen = ["127.0.0.1:8080"]
max_connections = 0
[[upstreams]]
name = "b"
targets = [{ address = "127.0.0.1:9001" }]
[[routes]]
path_prefix = "/"
upstream = "b"
"#;
        assert!(
            Config::from_toml_str(bad_conns)
                .unwrap()
                .validate()
                .is_err()
        );

        let bad_tls = r#"
[server]
listen = []
[tls]
listen = ["127.0.0.1:8443"]
cert_path = "/nonexistent/cert.pem"
key_path = "/nonexistent/key.pem"
[[upstreams]]
name = "b"
targets = [{ address = "127.0.0.1:9001" }]
[[routes]]
path_prefix = "/"
upstream = "b"
"#;
        assert!(Config::from_toml_str(bad_tls).unwrap().validate().is_err());

        let bad_rl = r#"
[server]
listen = ["127.0.0.1:8080"]
[server.rate_limit]
requests_per_second = 0.0
burst = 10
[[upstreams]]
name = "b"
targets = [{ address = "127.0.0.1:9001" }]
[[routes]]
path_prefix = "/"
upstream = "b"
"#;
        assert!(Config::from_toml_str(bad_rl).unwrap().validate().is_err());

        let bad_acme_wildcard = r#"
[server]
listen = ["127.0.0.1:8080"]
[tls]
listen = ["127.0.0.1:8443"]
[tls.acme]
domains = ["*.example.com"]
email = "ops@example.com"
[[upstreams]]
name = "b"
targets = [{ address = "127.0.0.1:9001" }]
[[routes]]
path_prefix = "/"
upstream = "b"
"#;
        assert!(
            Config::from_toml_str(bad_acme_wildcard)
                .unwrap()
                .validate()
                .is_err()
        );
    }
}
