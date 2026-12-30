//! TLS termination configuration and PEM certificate/key loader powered by `tokio-rustls`.
//!
//! Supports TLS 1.3 (including post-quantum key exchange via `aws-lc-rs`) and TLS 1.2,
//! ALPN protocol negotiation (`h2`, `http/1.1`), and lock-free certificate rotation on
//! `SIGHUP` because [`TlsAcceptor`] is stored inside the immutable
//! [`crate::config::reload::AppState`] snapshot swapped via `ArcSwap`.

use std::fs::File;
use std::io::BufReader;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig as RustlsServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;

use crate::config::TlsConfig;

/// Loads PEM certificate chain and private key from disk and constructs a [`TlsAcceptor`].
pub fn build_tls_acceptor(cfg: &TlsConfig) -> Result<TlsAcceptor> {
    let cert_file = File::open(&cfg.cert_path).with_context(|| {
        format!(
            "failed to open TLS certificate '{}'",
            cfg.cert_path.display()
        )
    })?;
    let mut cert_reader = BufReader::new(cert_file);
    let certs = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse PEM certs in '{}'", cfg.cert_path.display()))?;
    if certs.is_empty() {
        bail!(
            "TLS certificate file '{}' contains no certificates",
            cfg.cert_path.display()
        );
    }

    let key_file = File::open(&cfg.key_path).with_context(|| {
        format!(
            "failed to open TLS private key '{}'",
            cfg.key_path.display()
        )
    })?;
    let mut key_reader = BufReader::new(key_file);
    let key = rustls_pemfile::private_key(&mut key_reader)
        .with_context(|| format!("failed to parse PEM key in '{}'", cfg.key_path.display()))?
        .with_context(|| {
            format!(
                "TLS private key file '{}' contains no private key",
                cfg.key_path.display()
            )
        })?;

    let provider = Arc::new(aws_lc_rs::default_provider());
    let mut server_cfg = RustlsServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("invalid TLS certificate/key pair")?;

    server_cfg.alpn_protocols = cfg
        .alpn_protocols
        .iter()
        .map(|p| p.as_bytes().to_vec())
        .collect();

    Ok(TlsAcceptor::from(Arc::new(server_cfg)))
}
