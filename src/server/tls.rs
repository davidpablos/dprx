//! TLS termination, SNI multi-certificate resolution, and PEM loader powered by `tokio-rustls`.
//!
//! Supports:
//! - TLS 1.3 (including post-quantum key exchange via `aws-lc-rs`) and TLS 1.2
//! - ALPN protocol negotiation (`h2`, `http/1.1`)
//! - Multi-domain SNI resolution (`SniCertResolver`) with exact matches, single-label wildcards
//!   (`*.example.com`), and a default fallback certificate
//! - Lock-free atomic certificate updates via `ArcSwap` for both `SIGHUP` static reloads
//!   and live ACME certificate issuance/renewal

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Cursor};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use arc_swap::ArcSwap;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig as RustlsServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;

use crate::config::TlsConfig;

/// Immutable certificate lookup table swapped lock-free inside [`SniCertResolver`].
#[derive(Default, Clone)]
pub struct CertTable {
    exact: HashMap<String, Arc<CertifiedKey>>,
    wildcards: HashMap<String, Arc<CertifiedKey>>,
    default: Option<Arc<CertifiedKey>>,
}

impl CertTable {
    /// Inserts a certificate for one or more domains (`"api.example.com"` or `"*.example.com"`).
    pub fn insert(&mut self, domains: &[String], key: Arc<CertifiedKey>) {
        if self.default.is_none() {
            self.default = Some(Arc::clone(&key));
        }
        for raw in domains {
            let domain = raw.trim().to_ascii_lowercase();
            if let Some(suffix) = domain.strip_prefix("*.") {
                if !suffix.is_empty() {
                    self.wildcards.insert(suffix.to_string(), Arc::clone(&key));
                }
            } else if !domain.is_empty() {
                self.exact.insert(domain, Arc::clone(&key));
            }
        }
    }

    pub fn set_default(&mut self, key: Arc<CertifiedKey>) {
        self.default = Some(key);
    }

    #[inline]
    pub fn resolve_name(&self, server_name: Option<&str>) -> Option<Arc<CertifiedKey>> {
        if let Some(raw_name) = server_name {
            let name = raw_name.trim_end_matches('.').to_ascii_lowercase();
            if let Some(ck) = self.exact.get(&name) {
                return Some(Arc::clone(ck));
            }
            // Single-label wildcard match: `foo.example.com` -> `example.com`.
            if let Some((_, parent)) = name.split_once('.')
                && let Some(ck) = self.wildcards.get(parent)
            {
                return Some(Arc::clone(ck));
            }
        }
        self.default.clone()
    }
}

/// Lock-free SNI certificate resolver shared between [`TlsAcceptor`] and optional ACME tasks.
#[derive(Debug)]
pub struct SniCertResolver {
    table: ArcSwap<CertTable>,
}

impl std::fmt::Debug for CertTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertTable")
            .field("exact_count", &self.exact.len())
            .field("wildcard_count", &self.wildcards.len())
            .field("has_default", &self.default.is_some())
            .finish()
    }
}

impl SniCertResolver {
    pub fn new(table: CertTable) -> Arc<Self> {
        Arc::new(Self {
            table: ArcSwap::from_pointee(table),
        })
    }

    /// Atomically installs or updates a certificate for `domains` (used by ACME issuance/renewal).
    pub fn upsert_cert(&self, domains: &[String], key: Arc<CertifiedKey>) {
        let mut next = (**self.table.load()).clone();
        next.insert(domains, key);
        self.table.store(Arc::new(next));
    }

    /// Replaces the entire static certificate table (preserving any ACME certs passed in).
    pub fn replace_table(&self, table: CertTable) {
        self.table.store(Arc::new(table));
    }
}

impl ResolvesServerCert for SniCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.table.load().resolve_name(client_hello.server_name())
    }
}

/// Parses a PEM certificate chain and private key from files on disk into a [`CertifiedKey`].
pub fn load_certified_key(cert_path: &Path, key_path: &Path) -> Result<Arc<CertifiedKey>> {
    let cert_file = File::open(cert_path)
        .with_context(|| format!("failed to open TLS certificate '{}'", cert_path.display()))?;
    let mut cert_reader = BufReader::new(cert_file);
    let certs = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse PEM certs in '{}'", cert_path.display()))?;
    if certs.is_empty() {
        bail!(
            "TLS certificate file '{}' contains no certificates",
            cert_path.display()
        );
    }

    let key_file = File::open(key_path)
        .with_context(|| format!("failed to open TLS private key '{}'", key_path.display()))?;
    let mut key_reader = BufReader::new(key_file);
    let key = rustls_pemfile::private_key(&mut key_reader)
        .with_context(|| format!("failed to parse PEM key in '{}'", key_path.display()))?
        .with_context(|| {
            format!(
                "TLS private key file '{}' contains no private key",
                key_path.display()
            )
        })?;

    let signing_key = aws_lc_rs::sign::any_supported_type(&key)
        .with_context(|| format!("unsupported TLS private key in '{}'", key_path.display()))?;
    let ck = CertifiedKey::new(certs, signing_key);
    ck.keys_match().with_context(|| {
        format!(
            "TLS certificate '{}' does not match private key '{}'",
            cert_path.display(),
            key_path.display()
        )
    })?;
    Ok(Arc::new(ck))
}

/// Parses PEM certificate chain and private key strings in memory into a [`CertifiedKey`].
pub fn certified_key_from_pem(cert_pem: &str, key_pem: &str) -> Result<Arc<CertifiedKey>> {
    let mut cert_reader = Cursor::new(cert_pem.as_bytes());
    let certs = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .context("failed to parse PEM certificate chain")?;
    if certs.is_empty() {
        bail!("PEM certificate chain is empty");
    }

    let mut key_reader = Cursor::new(key_pem.as_bytes());
    let key = rustls_pemfile::private_key(&mut key_reader)
        .context("failed to parse PEM private key")?
        .context("PEM private key data contains no key")?;

    let signing_key =
        aws_lc_rs::sign::any_supported_type(&key).context("unsupported TLS private key")?;
    let ck = CertifiedKey::new(certs, signing_key);
    ck.keys_match()
        .context("certificate public key does not match private key")?;
    Ok(Arc::new(ck))
}

/// Builds a [`TlsAcceptor`] backed by [`SniCertResolver`] from `[tls]` configuration.
///
/// Returns both the [`TlsAcceptor`] and the shared [`SniCertResolver`] handle so an ACME
/// background task can inject newly issued or renewed certificates atomically at runtime.
pub fn build_tls_acceptor_with_resolver(
    cfg: &TlsConfig,
) -> Result<(TlsAcceptor, Arc<SniCertResolver>)> {
    let mut table = CertTable::default();

    for entry in &cfg.certificates {
        let ck = load_certified_key(&entry.cert_path, &entry.key_path)?;
        table.insert(&entry.domains, ck);
    }

    if let (Some(cert_path), Some(key_path)) = (&cfg.cert_path, &cfg.key_path) {
        let default_ck = load_certified_key(cert_path, key_path)?;
        table.set_default(default_ck);
    }

    let resolver = SniCertResolver::new(table);
    let provider = Arc::new(aws_lc_rs::default_provider());
    let mut server_cfg = RustlsServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?
        .with_no_client_auth()
        .with_cert_resolver(Arc::clone(&resolver) as Arc<dyn ResolvesServerCert>);

    server_cfg.alpn_protocols = cfg
        .alpn_protocols
        .iter()
        .map(|p| p.as_bytes().to_vec())
        .collect();

    Ok((TlsAcceptor::from(Arc::new(server_cfg)), resolver))
}

/// Convenience wrapper returning only the [`TlsAcceptor`].
pub fn build_tls_acceptor(cfg: &TlsConfig) -> Result<TlsAcceptor> {
    let (acceptor, _) = build_tls_acceptor_with_resolver(cfg)?;
    Ok(acceptor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_cert(san: &str) -> Arc<CertifiedKey> {
        let ck = rcgen::generate_simple_self_signed(vec![san.to_string()]).expect("self-signed");
        certified_key_from_pem(&ck.cert.pem(), &ck.key_pair.serialize_pem()).expect("certified key")
    }

    #[test]
    fn sni_resolver_matches_exact_wildcard_and_default() {
        let default_ck = make_cert("default.local");
        let api_ck = make_cert("api.example.com");
        let wild_ck = make_cert("*.example.com");

        let mut table = CertTable::default();
        table.set_default(Arc::clone(&default_ck));
        table.insert(&["api.example.com".into()], Arc::clone(&api_ck));
        table.insert(&["*.example.com".into()], Arc::clone(&wild_ck));

        // Exact match takes precedence over wildcard.
        let got_api = table.resolve_name(Some("API.EXAMPLE.COM")).expect("api");
        assert_eq!(got_api.cert[0], api_ck.cert[0]);

        // Single-label wildcard match.
        let got_blog = table.resolve_name(Some("blog.example.com")).expect("blog");
        assert_eq!(got_blog.cert[0], wild_ck.cert[0]);

        // Multi-label subdomain does NOT match single-label wildcard -> falls back to default.
        let got_deep = table
            .resolve_name(Some("a.b.example.com"))
            .expect("fallback");
        assert_eq!(got_deep.cert[0], default_ck.cert[0]);

        // Missing SNI -> falls back to default.
        let got_none = table.resolve_name(None).expect("default");
        assert_eq!(got_none.cert[0], default_ck.cert[0]);
    }
}
