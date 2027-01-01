//! Pure-Rust RFC 8555 ACME (Let's Encrypt) HTTP-01 automatic certificate manager.
//!
//! # Lifecycle
//! 1. **Startup cache load:** scans `acme.cache_dir` for cached `<domain>.crt.pem` / `<domain>.key.pem`
//!    pairs and injects any valid certificates immediately into [`SniCertResolver`].
//! 2. **HTTP-01 challenge responder:** [`AcmeChallengeStore`] maps active challenge tokens to their
//!    RFC 8555 key authorizations (`<token>.<jwk-thumbprint>`), served directly by `dprx`'s HTTP
//!    listeners under `/.well-known/acme-challenge/<token>` before routing or HTTPS redirects.
//! 3. **Automatic issuance & renewal:** runs an initial check on startup and then periodically every
//!    `check_interval_secs`. Any domain missing a certificate or expiring within `renew_before_days`
//!    executes the full ACME v2 flow (`directory` -> `newNonce` -> `newAccount` -> `newOrder` ->
//!    `HTTP-01` -> `finalize` with `rcgen` CSR -> download fullchain PEM), persists the cert/key to
//!    disk, and atomically updates [`SniCertResolver`] with zero downtime.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http::{Method, Request, StatusCode, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::aws_lc_rs as rustls_crypto;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig as RustlsClientConfig, RootCertStore};
use tracing::{debug, error, info, warn};
use x509_parser::prelude::FromDer;

use crate::config::AcmeConfig;
use crate::metrics::Metrics;
use crate::server::tls::{SniCertResolver, certified_key_from_pem, load_certified_key};

pub const ACME_CHALLENGE_PREFIX: &str = "/.well-known/acme-challenge/";

/// Concurrent store mapping active HTTP-01 tokens to their RFC 8555 key authorizations.
#[derive(Default)]
pub struct AcmeChallengeStore {
    tokens: RwLock<HashMap<String, String>>,
}

impl AcmeChallengeStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn insert(&self, token: String, key_auth: String) {
        if let Ok(mut map) = self.tokens.write() {
            map.insert(token, key_auth);
        }
    }

    pub fn remove(&self, token: &str) {
        if let Ok(mut map) = self.tokens.write() {
            map.remove(token);
        }
    }

    pub fn get(&self, token: &str) -> Option<String> {
        self.tokens
            .read()
            .ok()
            .and_then(|map| map.get(token).cloned())
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Directory {
    new_nonce: String,
    new_account: String,
    new_order: String,
}

#[derive(Debug, Deserialize)]
struct OrderResponse {
    status: String,
    #[serde(default)]
    authorizations: Vec<String>,
    finalize: String,
    #[serde(default)]
    certificate: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AuthzResponse {
    status: String,
    #[serde(default)]
    challenges: Vec<ChallengeObject>,
}

#[derive(Debug, Deserialize)]
struct ChallengeObject {
    #[serde(rename = "type")]
    kind: String,
    url: String,
    token: String,
    status: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct AccountMeta {
    account_url: String,
    directory_url: String,
}

/// Loads any already-cached certificates from `cfg.cache_dir` into `resolver` at startup.
pub fn load_cached_acme_certs(cfg: &AcmeConfig, resolver: &SniCertResolver) {
    for domain in &cfg.domains {
        let (cert_path, key_path) = domain_cert_paths(&cfg.cache_dir, domain);
        if cert_path.exists() && key_path.exists() {
            match load_certified_key(&cert_path, &key_path) {
                Ok(ck) => {
                    resolver.upsert_cert(std::slice::from_ref(domain), ck);
                    info!(domain = %domain, "loaded cached ACME certificate");
                }
                Err(e) => {
                    warn!(domain = %domain, error = %e, "ignoring unreadable cached ACME certificate");
                }
            }
        }
    }
}

/// Spawns the background ACME issuance and renewal task.
pub fn spawn_acme_manager(
    cfg: AcmeConfig,
    resolver: Arc<SniCertResolver>,
    challenges: Arc<AcmeChallengeStore>,
    metrics: Arc<Metrics>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let check_interval = Duration::from_secs(cfg.check_interval_secs);

        loop {
            for domain in &cfg.domains {
                if *shutdown_rx.borrow() {
                    return;
                }
                if needs_renewal(&cfg.cache_dir, domain, cfg.renew_before_days) {
                    info!(domain = %domain, directory = %cfg.directory_url, "issuing/renewing ACME certificate");
                    match obtain_certificate(&cfg, domain, &challenges).await {
                        Ok((cert_pem, key_pem)) => {
                            if let Err(e) =
                                persist_cert(&cfg.cache_dir, domain, &cert_pem, &key_pem)
                            {
                                error!(domain = %domain, error = %e, "failed to persist ACME certificate");
                            }
                            match certified_key_from_pem(&cert_pem, &key_pem) {
                                Ok(ck) => {
                                    resolver.upsert_cert(std::slice::from_ref(domain), ck);
                                    metrics.inc_acme_renewals();
                                    info!(domain = %domain, "ACME certificate installed live");
                                }
                                Err(e) => {
                                    error!(domain = %domain, error = %e, "failed to load issued ACME certificate");
                                }
                            }
                        }
                        Err(e) => {
                            error!(domain = %domain, error = %e, "ACME certificate issuance failed");
                        }
                    }
                }
            }

            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(check_interval) => {}
            }
        }
    })
}

/// Checks whether a cached certificate for `domain` is missing, invalid, or expiring within `renew_before_days`.
pub fn needs_renewal(cache_dir: &Path, domain: &str, renew_before_days: u64) -> bool {
    let (cert_path, key_path) = domain_cert_paths(cache_dir, domain);
    if !cert_path.exists() || !key_path.exists() {
        return true;
    }
    let Ok(pem_str) = fs::read_to_string(&cert_path) else {
        return true;
    };
    let Ok(not_after_unix) = extract_leaf_not_after_unix(&pem_str) else {
        return true;
    };
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let threshold = (renew_before_days * 86_400) as i64;
    not_after_unix - now_unix <= threshold
}

/// Extracts the Unix timestamp of `notAfter` from the first (leaf) PEM certificate.
pub fn extract_leaf_not_after_unix(cert_pem: &str) -> Result<i64> {
    let mut cursor = std::io::Cursor::new(cert_pem.as_bytes());
    let first = rustls_pemfile::certs(&mut cursor)
        .next()
        .context("empty PEM certificate")?
        .context("invalid PEM certificate")?;
    let (_, x509) = x509_parser::certificate::X509Certificate::from_der(first.as_ref())
        .map_err(|e| anyhow!("failed to parse X.509 leaf cert: {e}"))?;
    Ok(x509.validity().not_after.timestamp())
}

/// Runs a complete RFC 8555 HTTP-01 ACME certificate order for `domain`.
pub async fn obtain_certificate(
    cfg: &AcmeConfig,
    domain: &str,
    challenges: &AcmeChallengeStore,
) -> Result<(String, String)> {
    fs::create_dir_all(&cfg.cache_dir).with_context(|| {
        format!(
            "failed to create ACME cache directory '{}'",
            cfg.cache_dir.display()
        )
    })?;

    let mut client = AcmeHttpClient::new(&cfg.cache_dir, &cfg.directory_url)?;
    let dir: Directory = client.get_json(&cfg.directory_url).await?;
    client.fetch_nonce(&dir.new_nonce).await?;

    // Step 1: Register or load ACME account.
    client.ensure_account(&dir.new_account, &cfg.email).await?;

    // Step 2: Create new order for domain.
    let order_payload = json!({
        "identifiers": [{ "type": "dns", "value": domain }]
    });
    let (order_status, order_headers, order_body) = client
        .post_jws(&dir.new_order, Some(&order_payload), false)
        .await?;
    if !order_status.is_success() {
        bail!("ACME newOrder failed ({order_status}): {order_body}");
    }
    let order_url = order_headers
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut order: OrderResponse =
        serde_json::from_str(&order_body).context("invalid ACME order JSON")?;

    // Step 3: Complete HTTP-01 challenges for each authorization.
    let thumbprint = client.jwk_thumbprint()?;
    for authz_url in &order.authorizations {
        let (_, _, authz_body) = client.post_jws(authz_url, None, false).await?;
        let authz: AuthzResponse =
            serde_json::from_str(&authz_body).context("invalid ACME authorization JSON")?;
        if authz.status == "valid" {
            continue;
        }
        let http01 = authz
            .challenges
            .iter()
            .find(|c| c.kind == "http-01")
            .context("ACME authorization does not offer an http-01 challenge")?;

        let token = http01.token.clone();
        let key_auth = format!("{token}.{thumbprint}");
        challenges.insert(token.clone(), key_auth);

        // Ensure cleanup even on failure.
        let challenge_result = async {
            let empty_obj = json!({});
            let (ch_status, _, ch_body) = client
                .post_jws(&http01.url, Some(&empty_obj), false)
                .await?;
            if !ch_status.is_success() {
                bail!("ACME challenge trigger failed ({ch_status}): {ch_body}");
            }

            // Poll authorization until valid or invalid.
            for _ in 0..30 {
                let (_, _, poll_body) = client.post_jws(authz_url, None, false).await?;
                let polled: AuthzResponse = serde_json::from_str(&poll_body)?;
                match polled.status.as_str() {
                    "valid" => return Ok(()),
                    "invalid" => bail!("ACME authorization became invalid for '{domain}': {poll_body}"),
                    _ => {
                        debug!(domain = %domain, status = %polled.status, challenge_status = %http01.status, "waiting for ACME authorization");
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
            bail!("timed out waiting for ACME authorization for '{domain}'")
        }
        .await;

        challenges.remove(&token);
        challenge_result?;
    }

    // Step 4: Generate domain keypair + CSR via `rcgen` and finalize order.
    let domain_key = rcgen::KeyPair::generate().context("failed to generate domain keypair")?;
    let mut params = rcgen::CertificateParams::new(vec![domain.to_string()])
        .context("failed to build CSR params")?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    let csr = params
        .serialize_request(&domain_key)
        .context("failed to serialize CSR")?;
    let csr_b64 = URL_SAFE_NO_PAD.encode(csr.der());

    let finalize_payload = json!({ "csr": csr_b64 });
    let (fin_status, _, fin_body) = client
        .post_jws(&order.finalize, Some(&finalize_payload), false)
        .await?;
    if !fin_status.is_success() {
        bail!("ACME finalize failed ({fin_status}): {fin_body}");
    }
    order = serde_json::from_str(&fin_body).context("invalid ACME finalize response")?;

    // Step 5: Poll order until certificate URL is ready.
    let mut cert_url = order.certificate.clone();
    if cert_url.is_none()
        && let Some(ref poll_url) = order_url
    {
        for _ in 0..30 {
            let (_, _, poll_body) = client.post_jws(poll_url, None, false).await?;
            let polled: OrderResponse = serde_json::from_str(&poll_body)?;
            if let Some(url) = polled.certificate {
                cert_url = Some(url);
                break;
            }
            if polled.status == "invalid" {
                bail!("ACME order became invalid for '{domain}': {poll_body}");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    let cert_url = cert_url.context("ACME order did not return a certificate URL")?;

    // Step 6: Download PEM certificate chain via POST-as-GET.
    let (cert_status, _, cert_pem) = client.post_jws(&cert_url, None, false).await?;
    if !cert_status.is_success() {
        bail!("ACME certificate download failed ({cert_status}): {cert_pem}");
    }
    let key_pem = domain_key.serialize_pem();
    Ok((cert_pem, key_pem))
}

fn domain_cert_paths(cache_dir: &Path, domain: &str) -> (PathBuf, PathBuf) {
    let safe = sanitize_domain_filename(domain);
    (
        cache_dir.join(format!("{safe}.crt.pem")),
        cache_dir.join(format!("{safe}.key.pem")),
    )
}

fn sanitize_domain_filename(domain: &str) -> String {
    domain
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

fn persist_cert(cache_dir: &Path, domain: &str, cert_pem: &str, key_pem: &str) -> Result<()> {
    fs::create_dir_all(cache_dir)?;
    let (cert_path, key_path) = domain_cert_paths(cache_dir, domain);
    fs::write(&cert_path, cert_pem)?;
    fs::write(&key_path, key_pem)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

struct AcmeHttpClient {
    cache_dir: PathBuf,
    directory_url: String,
    new_nonce_url: Option<String>,
    key_pair: EcdsaKeyPair,
    account_url: Option<String>,
    nonce: Option<String>,
    tls_connector: TlsConnector,
}

impl AcmeHttpClient {
    fn new(cache_dir: &Path, directory_url: &str) -> Result<Self> {
        let rng = SystemRandom::new();
        let key_path = cache_dir.join("account.pkcs8.pem");
        let key_pair = if key_path.exists() {
            let pem_text = fs::read_to_string(&key_path)?;
            let parsed = pem::parse(&pem_text).context("invalid cached ACME account key PEM")?;
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, parsed.contents())
                .map_err(|e| anyhow!("failed to load cached ACME account key: {e}"))?
        } else {
            let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                .map_err(|e| anyhow!("failed to generate ACME account key: {e}"))?;
            let encoded = pem::encode(&pem::Pem::new("PRIVATE KEY", doc.as_ref()));
            fs::write(&key_path, encoded)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
            }
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, doc.as_ref())
                .map_err(|e| anyhow!("failed to load generated ACME account key: {e}"))?
        };

        let meta_path = cache_dir.join("account.meta.json");
        let account_url = if meta_path.exists() {
            fs::read_to_string(&meta_path)
                .ok()
                .and_then(|s| serde_json::from_str::<AccountMeta>(&s).ok())
                .filter(|m| m.directory_url == directory_url)
                .map(|m| m.account_url)
        } else {
            None
        };

        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_cfg =
            RustlsClientConfig::builder_with_provider(Arc::new(rustls_crypto::default_provider()))
                .with_safe_default_protocol_versions()
                .context("failed to configure ACME TLS client")?
                .with_root_certificates(roots)
                .with_no_client_auth();

        Ok(Self {
            cache_dir: cache_dir.to_path_buf(),
            directory_url: directory_url.to_string(),
            new_nonce_url: None,
            key_pair,
            account_url,
            nonce: None,
            tls_connector: TlsConnector::from(Arc::new(tls_cfg)),
        })
    }

    fn jwk_json(&self) -> Result<Value> {
        let pub_bytes = self.key_pair.public_key().as_ref();
        // Uncompressed P-256 point: 0x04 || X (32 bytes) || Y (32 bytes)
        if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
            bail!("unexpected ECDSA P-256 public key format");
        }
        let x = URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]);
        let y = URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]);
        Ok(json!({
            "crv": "P-256",
            "kty": "EC",
            "x": x,
            "y": y
        }))
    }

    fn jwk_thumbprint(&self) -> Result<String> {
        let pub_bytes = self.key_pair.public_key().as_ref();
        if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
            bail!("unexpected ECDSA P-256 public key format");
        }
        let x = URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]);
        let y = URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]);
        // RFC 7638 canonical JSON (lexicographically ordered keys, no whitespace).
        let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#);
        let hash = digest(&SHA256, canonical.as_bytes());
        Ok(URL_SAFE_NO_PAD.encode(hash.as_ref()))
    }

    async fn ensure_account(&mut self, new_account_url: &str, email: &str) -> Result<()> {
        if self.account_url.is_some() {
            return Ok(());
        }
        let payload = json!({
            "termsOfServiceAgreed": true,
            "contact": [format!("mailto:{email}")]
        });
        let (status, headers, body) = self.post_jws(new_account_url, Some(&payload), true).await?;
        if !status.is_success() {
            bail!("ACME newAccount failed ({status}): {body}");
        }
        let location = headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .context("ACME newAccount response missing Location header")?
            .to_string();
        self.account_url = Some(location.clone());

        let meta = AccountMeta {
            account_url: location,
            directory_url: self.directory_url.clone(),
        };
        let _ = fs::write(
            self.cache_dir.join("account.meta.json"),
            serde_json::to_string_pretty(&meta)?,
        );
        Ok(())
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&mut self, url: &str) -> Result<T> {
        let (status, _, body) = self.raw_request(Method::GET, url, None, None).await?;
        if !status.is_success() {
            bail!("ACME GET {url} failed ({status}): {body}");
        }
        serde_json::from_str(&body).with_context(|| format!("invalid JSON from {url}"))
    }

    async fn fetch_nonce(&mut self, new_nonce_url: &str) -> Result<()> {
        self.new_nonce_url = Some(new_nonce_url.to_string());
        let (status, headers, _) = self
            .raw_request(Method::HEAD, new_nonce_url, None, None)
            .await?;
        if !status.is_success() {
            bail!("ACME HEAD newNonce failed ({status})");
        }
        let nonce = headers
            .get("replay-nonce")
            .and_then(|v| v.to_str().ok())
            .context("ACME newNonce missing Replay-Nonce header")?
            .to_string();
        self.nonce = Some(nonce);
        Ok(())
    }

    async fn post_jws(
        &mut self,
        url: &str,
        payload: Option<&Value>,
        use_jwk: bool,
    ) -> Result<(StatusCode, http::HeaderMap, String)> {
        const MAX_BAD_NONCE_RETRIES: usize = 3;

        for attempt in 0..=MAX_BAD_NONCE_RETRIES {
            if self.nonce.is_none()
                && let Some(nonce_url) = self.new_nonce_url.clone()
            {
                self.fetch_nonce(&nonce_url).await?;
            }
            let nonce = self
                .nonce
                .take()
                .context("ACME client has no Replay-Nonce")?;

            let protected_obj = if use_jwk {
                json!({
                    "alg": "ES256",
                    "jwk": self.jwk_json()?,
                    "nonce": nonce,
                    "url": url
                })
            } else {
                let kid = self
                    .account_url
                    .as_deref()
                    .context("ACME account URL not initialized")?;
                json!({
                    "alg": "ES256",
                    "kid": kid,
                    "nonce": nonce,
                    "url": url
                })
            };

            let protected_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&protected_obj)?);
            let payload_b64 = match payload {
                Some(v) => URL_SAFE_NO_PAD.encode(serde_json::to_vec(v)?),
                None => String::new(), // RFC 8555 POST-as-GET
            };

            let signing_input = format!("{protected_b64}.{payload_b64}");
            let rng = SystemRandom::new();
            let sig = self
                .key_pair
                .sign(&rng, signing_input.as_bytes())
                .map_err(|e| anyhow!("ES256 signing failed: {e}"))?;
            let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());

            let jws_body = serde_json::to_vec(&json!({
                "protected": protected_b64,
                "payload": payload_b64,
                "signature": sig_b64
            }))?;

            let (status, headers, body) = self
                .raw_request(
                    Method::POST,
                    url,
                    Some("application/jose+json"),
                    Some(Bytes::from(jws_body)),
                )
                .await?;

            if let Some(next_nonce) = headers.get("replay-nonce").and_then(|v| v.to_str().ok()) {
                self.nonce = Some(next_nonce.to_string());
            }

            // RFC 8555 §6.5: retry with the fresh Replay-Nonce when CA reports `badNonce`.
            if status == StatusCode::BAD_REQUEST
                && is_bad_nonce_error(&body)
                && attempt < MAX_BAD_NONCE_RETRIES
            {
                debug!(
                    url = %url,
                    attempt = attempt + 1,
                    "ACME CA returned badNonce, retrying with fresh Replay-Nonce"
                );
                continue;
            }

            return Ok((status, headers, body));
        }

        bail!("ACME request exhausted badNonce retries for {url}")
    }

    async fn raw_request(
        &self,
        method: Method,
        raw_url: &str,
        content_type: Option<&str>,
        body: Option<Bytes>,
    ) -> Result<(StatusCode, http::HeaderMap, String)> {
        let uri: Uri = raw_url
            .parse()
            .with_context(|| format!("invalid ACME URL '{raw_url}'"))?;
        let is_https = uri.scheme_str() == Some("https");
        let host = uri.host().context("ACME URL missing host")?.to_string();
        let port = uri.port_u16().unwrap_or(if is_https { 443 } else { 80 });
        let pq = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");

        let mut req_builder = Request::builder()
            .method(method)
            .uri(pq)
            .header(
                header::HOST,
                if port == 80 || port == 443 {
                    host.clone()
                } else {
                    format!("{host}:{port}")
                },
            )
            .header(
                header::USER_AGENT,
                concat!("dprx/", env!("CARGO_PKG_VERSION")),
            );
        if let Some(ct) = content_type {
            req_builder = req_builder.header(header::CONTENT_TYPE, ct);
        }
        let req = req_builder
            .body(Full::new(body.unwrap_or_default()))
            .context("failed to build ACME HTTP request")?;

        let tcp = TcpStream::connect((host.as_str(), port))
            .await
            .with_context(|| format!("failed to connect to ACME server {host}:{port}"))?;

        let resp = if is_https {
            let server_name = ServerName::try_from(host.clone())
                .map_err(|_| anyhow!("invalid TLS server name '{host}'"))?;
            let tls = self
                .tls_connector
                .connect(server_name, tcp)
                .await
                .with_context(|| format!("TLS handshake failed with ACME server {host}:{port}"))?;
            let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
                .await
                .context("ACME HTTP/1.1 handshake failed")?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            sender
                .send_request(req)
                .await
                .context("ACME HTTPS request failed")?
        } else {
            let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
                .await
                .context("ACME HTTP/1.1 handshake failed")?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            sender
                .send_request(req)
                .await
                .context("ACME HTTP request failed")?
        };

        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .context("failed to read ACME response body")?
            .to_bytes();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Ok((status, headers, text))
    }
}

fn is_bad_nonce_error(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_string))
        .is_some_and(|t| t == "urn:ietf:params:acme:error:badNonce")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_x509_not_after_and_detects_renewal() {
        let ck = rcgen::generate_simple_self_signed(vec!["example.com".into()]).unwrap();
        let pem = ck.cert.pem();
        let not_after = extract_leaf_not_after_unix(&pem).expect("parse notAfter");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(not_after > now);

        let dir = tempfile::tempdir().unwrap();
        persist_cert(
            dir.path(),
            "example.com",
            &pem,
            &ck.key_pair.serialize_pem(),
        )
        .unwrap();
        // rcgen default cert lasts years -> 30-day renewal window should NOT trigger renewal.
        assert!(!needs_renewal(dir.path(), "example.com", 30));
        // Uncached domain MUST trigger renewal.
        assert!(needs_renewal(dir.path(), "other.com", 30));
    }

    #[test]
    fn challenge_store_inserts_reads_and_removes() {
        let store = AcmeChallengeStore::new();
        store.insert("tok123".into(), "tok123.thumb".into());
        assert_eq!(store.get("tok123").as_deref(), Some("tok123.thumb"));
        store.remove("tok123");
        assert!(store.get("tok123").is_none());
    }
}
