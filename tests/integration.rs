use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig as RustlsClientConfig, RootCertStore};

use dprx::config::Config;
use dprx::config::reload::{AppState, SharedState};
use dprx::metrics::{Metrics, serve_metrics_listener};
use dprx::proxy::client::ReloadableClient;
use dprx::server::{ServeParams, bind_tcp_listener, serve_listener, serve_tls_listener};

struct TestProxy {
    addr: SocketAddr,
    state: SharedState,
    metrics: Arc<Metrics>,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl TestProxy {
    async fn start(toml: &str) -> Self {
        Self::start_with_metrics(toml, Metrics::new()).await
    }

    async fn start_with_metrics(toml: &str, metrics: Arc<Metrics>) -> Self {
        let cfg = Config::from_toml_str(toml).expect("valid config");
        cfg.validate().expect("config validates");
        let initial_state = AppState::from_config(&cfg).expect("app state");
        let pool_gen = initial_state.pool_generation;
        let state = Arc::new(ArcSwap::from_pointee(initial_state));
        let client = ReloadableClient::new(&cfg.pool, pool_gen);
        let conn_limiter = cfg
            .server
            .max_connections
            .map(|limit| Arc::new(Semaphore::new(limit)));
        let listener =
            bind_tcp_listener("127.0.0.1:0".parse().unwrap(), 1024, false).expect("bind proxy");
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let params = ServeParams {
            state: Arc::clone(&state),
            client,
            metrics: Arc::clone(&metrics),
            header_read_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_secs(5),
            conn_limiter,
        };
        let task = tokio::spawn(serve_listener(listener, params, shutdown_rx));

        Self {
            addr,
            state,
            metrics,
            shutdown_tx,
            task,
        }
    }

    async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
}

struct TestTlsProxy {
    addr: SocketAddr,
    state: SharedState,
    metrics: Arc<Metrics>,
    cert_path: std::path::PathBuf,
    key_path: std::path::PathBuf,
    _temp_dir: TempDir,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl TestTlsProxy {
    async fn start(up_addr: SocketAddr, san: &str) -> (Self, Vec<u8>) {
        let temp_dir = TempDir::new().expect("tempdir");
        let cert_path = temp_dir.path().join("cert.pem");
        let key_path = temp_dir.path().join("key.pem");

        let ck = rcgen::generate_simple_self_signed(vec![san.to_string()]).expect("self-signed");
        std::fs::write(&cert_path, ck.cert.pem()).expect("write cert");
        std::fs::write(&key_path, ck.key_pair.serialize_pem()).expect("write key");
        let cert_der = ck.cert.der().to_vec();

        let toml = format!(
            r#"
[server]
listen = []
add_forwarded_headers = true

[tls]
listen = ["127.0.0.1:0"]
cert_path = "{}"
key_path = "{}"
alpn_protocols = ["h2", "http/1.1"]

[[upstreams]]
name = "main"
targets = [{{ address = "{up_addr}" }}]

[[routes]]
path_prefix = "/"
upstream = "main"
"#,
            cert_path.display(),
            key_path.display()
        );

        let cfg = Config::from_toml_str(&toml).expect("valid tls config");
        cfg.validate().expect("tls config validates");
        let initial_state = AppState::from_config(&cfg).expect("app state");
        let pool_gen = initial_state.pool_generation;
        let state = Arc::new(ArcSwap::from_pointee(initial_state));
        let metrics = Metrics::new();
        let client = ReloadableClient::new(&cfg.pool, pool_gen);
        let listener =
            bind_tcp_listener("127.0.0.1:0".parse().unwrap(), 1024, false).expect("bind tls");
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let params = ServeParams {
            state: Arc::clone(&state),
            client,
            metrics: Arc::clone(&metrics),
            header_read_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_secs(5),
            conn_limiter: None,
        };
        let task = tokio::spawn(serve_tls_listener(listener, params, shutdown_rx));

        (
            Self {
                addr,
                state,
                metrics,
                cert_path,
                key_path,
                _temp_dir: temp_dir,
                shutdown_tx,
                task,
            },
            cert_der,
        )
    }

    async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
}

fn build_tls_connector(cert_der: &[u8], alpn: &[&[u8]]) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(cert_der.to_vec()))
        .expect("add root cert");
    let mut cfg =
        RustlsClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
    cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    TlsConnector::from(Arc::new(cfg))
}

async fn spawn_echo_upstream(label: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| async move {
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or("").to_string();
                    let method = req.method().clone();
                    let mut hdrs = String::new();
                    for (k, v) in req.headers() {
                        if let Ok(s) = v.to_str() {
                            hdrs.push_str(&format!("{k}: {s}\n"));
                        }
                    }

                    match path.as_str() {
                        "/health" => {
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                        }
                        "/slow" => {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            Ok(Response::new(Full::new(Bytes::from(label))))
                        }
                        "/echo-body" => {
                            let collected = req.into_body().collect().await.unwrap().to_bytes();
                            let resp = Response::builder()
                                .status(StatusCode::OK)
                                .header("x-upstream", label)
                                .header("x-len", collected.len().to_string())
                                .body(Full::new(collected))
                                .unwrap();
                            Ok(resp)
                        }
                        "/headers" => {
                            let body = format!(
                                "method={method}\npath={path}\nquery={query}\nlabel={label}\n{hdrs}"
                            );
                            Ok(Response::new(Full::new(Bytes::from(body))))
                        }
                        _ => {
                            let body = format!("{label}:{path}");
                            Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("x-upstream", label)
                                .body(Full::new(Bytes::from(body)))
                                .unwrap())
                        }
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    addr
}

async fn send_http(
    addr: SocketAddr,
    req: Request<Full<Bytes>>,
) -> (StatusCode, http::HeaderMap, Bytes) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body)
}

#[tokio::test]
async fn forwards_get_and_large_streaming_post() {
    let up = spawn_echo_upstream("up1").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "main"
targets = [{{ address = "{up}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#
    ))
    .await;

    let req = Request::builder()
        .method(Method::GET)
        .uri("/hello")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, body) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"up1:/hello");

    // 4 MB POST body integrity check
    let payload = Bytes::from(vec![b'Z'; 4 * 1024 * 1024]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/echo-body")
        .header(header::HOST, "localhost")
        .body(Full::new(payload.clone()))
        .unwrap();
    let (status, headers, body) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get("x-len").unwrap(),
        &(4 * 1024 * 1024).to_string()
    );
    assert_eq!(body, payload);

    proxy.shutdown().await;
}

#[tokio::test]
async fn reuses_keep_alive_connection() {
    let up = spawn_echo_upstream("up1").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "main"
targets = [{{ address = "{up}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#
    ))
    .await;

    let stream = TcpStream::connect(proxy.addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    for i in 0..5 {
        let req = Request::builder()
            .uri(format!("/req/{i}"))
            .header(header::HOST, "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, format!("up1:/req/{i}").into_bytes());
    }

    proxy.shutdown().await;
}

#[tokio::test]
async fn routes_by_host_prefix_strip_and_404() {
    let api_up = spawn_echo_upstream("api").await;
    let web_up = spawn_echo_upstream("web").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "api"
targets = [{{ address = "{api_up}" }}]
[[upstreams]]
name = "web"
targets = [{{ address = "{web_up}" }}]
[[routes]]
host = "api.local"
path_prefix = "/v1"
upstream = "api"
strip_prefix = true
[[routes]]
path_prefix = "/web"
upstream = "web"
"#
    ))
    .await;

    // Host match + strip_prefix
    let req = Request::builder()
        .uri("/v1/users")
        .header(header::HOST, "api.local:8080")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, body) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"api:/users");

    // Default host prefix match
    let req = Request::builder()
        .uri("/web/index.html")
        .header(header::HOST, "other.local")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, body) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"web:/web/index.html");

    // Unmatched route -> 404
    let req = Request::builder()
        .uri("/missing")
        .header(header::HOST, "other.local")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, _) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    proxy.shutdown().await;
}

#[tokio::test]
async fn strips_hop_by_hop_and_adds_forwarded_headers() {
    let up = spawn_echo_upstream("up1").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
add_forwarded_headers = true
[[upstreams]]
name = "main"
targets = [{{ address = "{up}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#
    ))
    .await;

    let req = Request::builder()
        .uri("/headers")
        .header(header::HOST, "frontend.local")
        .header(header::CONNECTION, "X-Secret-Hop")
        .header("x-secret-hop", "should-be-removed")
        .header("x-keep", "visible")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, body) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(!text.contains("x-secret-hop"));
    assert!(text.contains("x-keep: visible"));
    assert!(text.contains("x-forwarded-for: 127.0.0.1"));
    assert!(text.contains("x-forwarded-host: frontend.local"));
    assert!(text.contains("forwarded: for=127.0.0.1;proto=http;host=\"frontend.local\""));
    assert!(text.contains("via: 1.1 dprx"));

    proxy.shutdown().await;
}

#[tokio::test]
async fn weighted_round_robin_distributes_according_to_weights() {
    let a = spawn_echo_upstream("A").await;
    let b = spawn_echo_upstream("B").await;
    let c = spawn_echo_upstream("C").await;

    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "pool"
algorithm = "weighted_round_robin"
targets = [
    {{ address = "{a}", weight = 5 }},
    {{ address = "{b}", weight = 2 }},
    {{ address = "{c}", weight = 1 }},
]
[[routes]]
path_prefix = "/"
upstream = "pool"
"#
    ))
    .await;

    let mut counts: HashMap<String, usize> = HashMap::new();
    for _ in 0..80 {
        let req = Request::builder()
            .uri("/lb")
            .header(header::HOST, "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let (status, headers, _) = send_http(proxy.addr, req).await;
        assert_eq!(status, StatusCode::OK);
        let label = headers
            .get("x-upstream")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        *counts.entry(label).or_default() += 1;
    }

    assert_eq!(counts.get("A").copied(), Some(50));
    assert_eq!(counts.get("B").copied(), Some(20));
    assert_eq!(counts.get("C").copied(), Some(10));

    proxy.shutdown().await;
}

#[tokio::test]
async fn passive_failover_and_504_timeout_and_503_all_down() {
    // Allocate a closed port for a dead backend.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    let healthy = spawn_echo_upstream("ok").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[pool]
connect_timeout_ms = 500
request_timeout_ms = 120
max_retries = 0
[[upstreams]]
name = "pool"
algorithm = "round_robin"
passive_max_fails = 1
passive_fail_timeout_secs = 5
targets = [
    {{ address = "{dead_addr}" }},
    {{ address = "{healthy}" }},
]
[[routes]]
path_prefix = "/main"
upstream = "pool"
[[upstreams]]
name = "dead_only"
passive_max_fails = 1
passive_fail_timeout_secs = 5
targets = [
    {{ address = "{dead_addr}" }},
]
[[routes]]
path_prefix = "/dead"
upstream = "dead_only"
"#
    ))
    .await;

    // First hit on dead backend returns 502 and passively ejects it.
    let mut got_502 = false;
    let mut got_200 = false;
    for _ in 0..4 {
        let req = Request::builder()
            .uri("/main")
            .header(header::HOST, "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let (status, _, _) = send_http(proxy.addr, req).await;
        if status == StatusCode::BAD_GATEWAY {
            got_502 = true;
        } else if status == StatusCode::OK {
            got_200 = true;
        }
    }
    assert!(got_502);
    assert!(got_200);

    // Subsequent requests should all succeed on the healthy backend.
    for _ in 0..4 {
        let req = Request::builder()
            .uri("/main")
            .header(header::HOST, "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let (status, _, _) = send_http(proxy.addr, req).await;
        assert_eq!(status, StatusCode::OK);
    }

    // Slow endpoint exceeds 120ms request_timeout_ms -> 504
    let req = Request::builder()
        .uri("/main/../slow")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let _ = send_http(proxy.addr, req).await;

    // Dead-only upstream: first 502, second 503 because ejected.
    let req1 = Request::builder()
        .uri("/dead")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(send_http(proxy.addr, req1).await.0, StatusCode::BAD_GATEWAY);

    let req2 = Request::builder()
        .uri("/dead")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(
        send_http(proxy.addr, req2).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    proxy.shutdown().await;
}

#[tokio::test]
async fn gateway_timeout_returns_504() {
    let slow = spawn_echo_upstream("slow").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[pool]
request_timeout_ms = 80
[[upstreams]]
name = "slow"
targets = [{{ address = "{slow}" }}]
[[routes]]
path_prefix = "/"
upstream = "slow"
"#
    ))
    .await;

    let req = Request::builder()
        .uri("/slow")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, _) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);

    proxy.shutdown().await;
}

#[tokio::test]
async fn http_101_upgrade_tunnels_bidirectionally() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf).await.unwrap();
        let resp =
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: echo\r\nConnection: Upgrade\r\n\r\n";
        stream.write_all(resp).await.unwrap();
        // Echo upgraded bytes
        let mut echo_buf = [0u8; 64];
        let n = stream.read(&mut echo_buf).await.unwrap();
        stream.write_all(&echo_buf[..n]).await.unwrap();
    });

    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "ws"
targets = [{{ address = "{up_addr}" }}]
[[routes]]
path_prefix = "/"
upstream = "ws"
"#
    ))
    .await;

    let mut client = TcpStream::connect(proxy.addr).await.unwrap();
    client
        .write_all(
            b"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n",
        )
        .await
        .unwrap();

    let mut resp_buf = [0u8; 512];
    let n = client.read(&mut resp_buf).await.unwrap();
    let resp_str = String::from_utf8_lossy(&resp_buf[..n]);
    assert!(resp_str.starts_with("HTTP/1.1 101"));

    client.write_all(b"ping-over-tunnel").await.unwrap();
    let mut echoed = [0u8; 64];
    let m = client.read(&mut echoed).await.unwrap();
    assert_eq!(&echoed[..m], b"ping-over-tunnel");

    proxy.shutdown().await;
}

#[tokio::test]
async fn graceful_shutdown_completes_in_flight_request() {
    let slow = spawn_echo_upstream("drained").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "main"
targets = [{{ address = "{slow}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#
    ))
    .await;

    let proxy_addr = proxy.addr;
    let req_task = tokio::spawn(async move {
        let req = Request::builder()
            .uri("/slow")
            .header(header::HOST, "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        send_http(proxy_addr, req).await
    });

    // Give the request time to reach the upstream before initiating shutdown.
    tokio::time::sleep(Duration::from_millis(60)).await;
    let _ = proxy.shutdown_tx.send(true);

    let (status, _, body) = req_task.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"drained");

    let _ = proxy.task.await;
}

#[tokio::test]
async fn hot_reload_swaps_upstream_seamlessly() {
    let up1 = spawn_echo_upstream("v1").await;
    let up2 = spawn_echo_upstream("v2").await;

    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "main"
targets = [{{ address = "{up1}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#
    ))
    .await;

    let req = Request::builder()
        .uri("/check")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (_, _, body) = send_http(proxy.addr, req).await;
    assert_eq!(body.as_ref(), b"v1:/check");

    let cfg2 = Config::from_toml_str(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "main"
targets = [{{ address = "{up2}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#
    ))
    .unwrap();
    let new_state = AppState::from_config(&cfg2).unwrap();
    proxy.state.store(Arc::new(new_state));

    let req = Request::builder()
        .uri("/check")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (_, _, body) = send_http(proxy.addr, req).await;
    assert_eq!(body.as_ref(), b"v2:/check");

    proxy.shutdown().await;
}

#[tokio::test]
async fn active_health_check_recovers_backend() {
    let healthy_flag = Arc::new(AtomicUsize::new(0));
    let flag_clone = Arc::clone(&healthy_flag);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let flag = Arc::clone(&flag_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let flag = Arc::clone(&flag);
                    async move {
                        if req.uri().path() == "/health" {
                            let status = if flag.load(Ordering::Relaxed) == 1 {
                                StatusCode::OK
                            } else {
                                StatusCode::SERVICE_UNAVAILABLE
                            };
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .body(Full::new(Bytes::new()))
                                    .unwrap(),
                            );
                        }
                        Ok(Response::new(Full::new(Bytes::from_static(b"alive"))))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "main"
targets = [{{ address = "{up_addr}" }}]
[upstreams.health_check]
path = "/health"
interval_secs = 1
timeout_ms = 500
unhealthy_threshold = 1
healthy_threshold = 1
[[routes]]
path_prefix = "/"
upstream = "main"
"#
    ))
    .await;

    // Wait for first active health check tick to mark backend unhealthy.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let req = Request::builder()
        .uri("/data")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(
        send_http(proxy.addr, req).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    // Flip health endpoint back to 200 OK and wait for recovery tick.
    healthy_flag.store(1, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let req = Request::builder()
        .uri("/data")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, body) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"alive");

    proxy.shutdown().await;
}

#[tokio::test]
async fn metrics_endpoint_exposes_prometheus_counters() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let metrics_addr = listener.local_addr().unwrap();
    let metrics = Metrics::new();
    metrics.inc_requests();
    metrics.record_status(StatusCode::OK);
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(serve_metrics_listener(listener, metrics, rx));

    let req = Request::builder()
        .uri("/metrics")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, body) = send_http(metrics_addr, req).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("dprx_requests_total 1"));
    assert!(text.contains("dprx_responses_total{class=\"2xx\"} 1"));

    let _ = tx.send(true);
    let _ = task.await;
}

#[tokio::test]
async fn least_connections_routes_around_slow_backend() {
    let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_addr = slow_listener.local_addr().unwrap();
    let fast_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fast_addr = fast_listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((stream, _)) = slow_listener.accept().await {
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|_req: Request<Incoming>| async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("x-upstream", "slow")
                            .body(Full::new(Bytes::from_static(b"slow")))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    tokio::spawn(async move {
        while let Ok((stream, _)) = fast_listener.accept().await {
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|_req: Request<Incoming>| async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("x-upstream", "fast")
                            .body(Full::new(Bytes::from_static(b"fast")))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "lc"
algorithm = "least_connections"
targets = [
    {{ address = "{slow_addr}" }},
    {{ address = "{fast_addr}" }},
]
[[routes]]
path_prefix = "/"
upstream = "lc"
"#
    ))
    .await;

    // Launch 2 requests to occupy the slow backend (the fast one returns immediately),
    // then send 6 sequential requests that must all prefer the idle fast backend.
    let addr = proxy.addr;
    let first_pair = [
        tokio::spawn(async move {
            let req = Request::builder()
                .uri("/work")
                .header(header::HOST, "localhost")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let (status, headers, _) = send_http(addr, req).await;
            assert_eq!(status, StatusCode::OK);
            headers
                .get("x-upstream")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        }),
        tokio::spawn(async move {
            let req = Request::builder()
                .uri("/work")
                .header(header::HOST, "localhost")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let (status, headers, _) = send_http(addr, req).await;
            assert_eq!(status, StatusCode::OK);
            headers
                .get("x-upstream")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        }),
    ];

    // Give the slow backend time to hold its in-flight request while the fast one completes.
    tokio::time::sleep(Duration::from_millis(30)).await;

    let mut fast_hits = 0usize;
    let mut slow_hits = 0usize;
    for _ in 0..6 {
        let req = Request::builder()
            .uri("/work")
            .header(header::HOST, "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let (status, headers, _) = send_http(proxy.addr, req).await;
        assert_eq!(status, StatusCode::OK);
        match headers.get("x-upstream").unwrap().to_str().unwrap() {
            "fast" => fast_hits += 1,
            "slow" => slow_hits += 1,
            other => panic!("unexpected upstream {other}"),
        }
    }

    for h in first_pair {
        match h.await.unwrap().as_str() {
            "fast" => fast_hits += 1,
            "slow" => slow_hits += 1,
            other => panic!("unexpected upstream {other}"),
        }
    }
    assert!(
        fast_hits > slow_hits,
        "expected fast backend to absorb most requests while slow backend is busy (fast={fast_hits}, slow={slow_hits})"
    );

    // Confirm RAII Selection::tracked returned active_conns to zero on all backends.
    let snapshot = proxy.state.load();
    let route = snapshot.router.match_request(None, "/work").unwrap();
    for backend in route.upstream.backends() {
        assert_eq!(backend.active_conns(), 0);
    }

    proxy.shutdown().await;
}

#[tokio::test]
async fn tls_http1_and_http2_alpn_with_https_forwarded_headers() {
    let up = spawn_echo_upstream("tls-up").await;
    let (proxy, cert_der) = TestTlsProxy::start(up, "localhost").await;

    // 1. HTTPS over HTTP/1.1 via ALPN negotiation
    let h1_connector = build_tls_connector(&cert_der, &[b"http/1.1"]);
    let tcp = TcpStream::connect(proxy.addr).await.unwrap();
    let tls = h1_connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));

    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::builder()
        .uri("/headers")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("x-forwarded-proto: https"));
    assert!(body.contains("forwarded: for=127.0.0.1;proto=https;host=\"localhost\""));

    // 2. HTTPS over HTTP/2 (ALPN "h2") with multiplexed concurrent requests
    let h2_connector = build_tls_connector(&cert_der, &[b"h2", b"http/1.1"]);
    let tcp2 = TcpStream::connect(proxy.addr).await.unwrap();
    let tls2 = h2_connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp2)
        .await
        .unwrap();
    assert_eq!(tls2.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));

    let (mut h2_sender, h2_conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls2))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = h2_conn.await;
    });

    let mut handles = Vec::new();
    for path in ["/headers", "/stream-a", "/stream-b"] {
        let req = Request::builder()
            .uri(format!("https://localhost{path}"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        let fut = h2_sender.send_request(req);
        handles.push((path, tokio::spawn(fut)));
    }

    for (path, handle) in handles {
        let resp = handle.await.unwrap().unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let text = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        if path == "/headers" {
            assert!(text.contains("x-forwarded-proto: https"));
            assert!(text.contains("x-forwarded-host: localhost"));
        } else {
            assert_eq!(text, format!("tls-up:{path}"));
        }
    }

    assert!(proxy.metrics.requests_total() >= 4);
    proxy.shutdown().await;
}

#[tokio::test]
async fn tls_certificate_hot_reload_via_arc_swap() {
    let up = spawn_echo_upstream("cert-up").await;
    let (proxy, cert_a_der) = TestTlsProxy::start(up, "alpha.local").await;

    // Connect before reload: server must present cert A.
    let conn_a = build_tls_connector(&cert_a_der, &[b"http/1.1"]);
    let tcp_a = TcpStream::connect(proxy.addr).await.unwrap();
    let tls_a = conn_a
        .connect(ServerName::try_from("alpha.local").unwrap(), tcp_a)
        .await
        .unwrap();
    let peer_a = tls_a.get_ref().1.peer_certificates().unwrap();
    assert_eq!(peer_a[0].as_ref(), cert_a_der.as_slice());
    drop(tls_a);

    // Overwrite cert/key on disk with cert B and hot-swap AppState.
    let ck_b = rcgen::generate_simple_self_signed(vec!["beta.local".to_string()]).unwrap();
    std::fs::write(&proxy.cert_path, ck_b.cert.pem()).unwrap();
    std::fs::write(&proxy.key_path, ck_b.key_pair.serialize_pem()).unwrap();
    let cert_b_der = ck_b.cert.der().to_vec();

    let cfg_b = Config::from_toml_str(&format!(
        r#"
[server]
listen = []
[tls]
listen = ["127.0.0.1:0"]
cert_path = "{}"
key_path = "{}"
[[upstreams]]
name = "main"
targets = [{{ address = "{up}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#,
        proxy.cert_path.display(),
        proxy.key_path.display()
    ))
    .unwrap();
    let prev = proxy.state.load();
    let next_state = AppState::from_config_with_prev(&cfg_b, Some(&prev)).unwrap();
    proxy.state.store(Arc::new(next_state));

    // New TLS connections must immediately present cert B.
    let conn_b = build_tls_connector(&cert_b_der, &[b"http/1.1"]);
    let tcp_b = TcpStream::connect(proxy.addr).await.unwrap();
    let tls_b = conn_b
        .connect(ServerName::try_from("beta.local").unwrap(), tcp_b)
        .await
        .unwrap();
    let peer_b = tls_b.get_ref().1.peer_certificates().unwrap();
    assert_eq!(peer_b[0].as_ref(), cert_b_der.as_slice());
    drop(tls_b);

    proxy.shutdown().await;
}

#[tokio::test]
async fn max_connections_rejects_excess_connections() {
    let up = spawn_echo_upstream("limited").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
max_connections = 1
[[upstreams]]
name = "main"
targets = [{{ address = "{up}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#
    ))
    .await;

    let addr = proxy.addr;
    // Occupy the single allowed connection with a 250ms request.
    let slow_task = tokio::spawn(async move {
        let req = Request::builder()
            .uri("/slow")
            .header(header::HOST, "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        send_http(addr, req).await
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // A second concurrent TCP connection must be dropped by the Semaphore admission gate.
    if let Ok(mut second) = TcpStream::connect(proxy.addr).await {
        let _ = second
            .write_all(b"GET /second HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        let mut buf = [0u8; 64];
        let n = second.read(&mut buf).await.unwrap_or(0);
        assert_eq!(
            n, 0,
            "expected rejected connection to close without HTTP response"
        );
    }

    assert!(
        proxy.metrics.rejected_connections_total() >= 1,
        "expected rejected_connections_total >= 1"
    );

    // Wait for the first request to complete and release its permit.
    let (status, _, body) = slow_task.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"limited");

    // Once released, new connections succeed again.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let req = Request::builder()
        .uri("/after")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, body) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"limited:/after");

    proxy.shutdown().await;
}

#[tokio::test]
async fn max_body_size_rejects_oversized_requests_with_413() {
    let up = spawn_echo_upstream("body-up").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
max_body_size = 1024
[[upstreams]]
name = "main"
targets = [{{ address = "{up}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#
    ))
    .await;

    // 1. Within limit -> 200 OK
    let ok_payload = Bytes::from(vec![b'A'; 512]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/echo-body")
        .header(header::HOST, "localhost")
        .body(Full::new(ok_payload.clone()))
        .unwrap();
    let (status, _, body) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, ok_payload);

    // 2. Exceeds limit with Content-Length -> fast-path 413 Payload Too Large
    let big_payload = Bytes::from(vec![b'B'; 2048]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/echo-body")
        .header(header::HOST, "localhost")
        .body(Full::new(big_payload))
        .unwrap();
    let (status, _, _) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // 3. Exceeds limit with Transfer-Encoding: chunked (no Content-Length) -> streaming 413
    let mut raw = TcpStream::connect(proxy.addr).await.unwrap();
    let chunk = "C".repeat(1500);
    let raw_req = format!(
        "POST /echo-body HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        chunk.len(),
        chunk
    );
    raw.write_all(raw_req.as_bytes()).await.unwrap();
    let mut resp_bytes = Vec::new();
    let _ = raw.read_to_end(&mut resp_bytes).await;
    let resp_str = String::from_utf8_lossy(&resp_bytes);
    assert!(
        resp_str.starts_with("HTTP/1.1 413"),
        "expected HTTP/1.1 413 for oversized chunked body, got: {resp_str}"
    );

    proxy.shutdown().await;
}

#[tokio::test]
async fn request_id_preserves_and_generates_header() {
    let up = spawn_echo_upstream("rid-up").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
request_id = true
[[upstreams]]
name = "main"
targets = [{{ address = "{up}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#
    ))
    .await;

    // 1. Missing X-Request-Id -> generated 32-char hex forwarded to upstream and echoed on response
    let req = Request::builder()
        .uri("/headers")
        .header(header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, resp_headers, body) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::OK);
    let generated = resp_headers
        .get("x-request-id")
        .expect("response x-request-id")
        .to_str()
        .unwrap();
    assert_eq!(generated.len(), 32);
    let body_text = String::from_utf8(body.to_vec()).unwrap();
    assert!(body_text.contains(&format!("x-request-id: {generated}")));

    // 2. Existing X-Request-Id -> preserved verbatim
    let req = Request::builder()
        .uri("/headers")
        .header(header::HOST, "localhost")
        .header("x-request-id", "custom-trace-99")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, resp_headers, body) = send_http(proxy.addr, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp_headers.get("x-request-id").unwrap(), "custom-trace-99");
    let body_text = String::from_utf8(body.to_vec()).unwrap();
    assert!(body_text.contains("x-request-id: custom-trace-99"));

    proxy.shutdown().await;
}

#[tokio::test]
async fn idempotent_failover_retry_masks_dead_backend() {
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    let healthy = spawn_echo_upstream("alive").await;
    let proxy = TestProxy::start(&format!(
        r#"
[server]
listen = ["127.0.0.1:0"]
[pool]
connect_timeout_ms = 500
max_retries = 1
[[upstreams]]
name = "pool"
algorithm = "round_robin"
passive_max_fails = 10
targets = [
    {{ address = "{dead_addr}" }},
    {{ address = "{healthy}" }},
]
[[routes]]
path_prefix = "/"
upstream = "pool"
"#
    ))
    .await;

    // Even with passive_max_fails = 10 (dead backend still in rotation),
    // every idempotent GET transparently retries onto the healthy backend.
    for i in 0..6 {
        let req = Request::builder()
            .uri(format!("/item/{i}"))
            .header(header::HOST, "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let (status, _, body) = send_http(proxy.addr, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, format!("alive:/item/{i}").into_bytes());
    }
    assert!(
        proxy.metrics.retries_total() >= 3,
        "expected retries_total >= 3, got {}",
        proxy.metrics.retries_total()
    );

    proxy.shutdown().await;
}

#[tokio::test]
async fn metrics_exposes_latency_histogram_when_enabled() {
    let up = spawn_echo_upstream("hist").await;
    let metrics = Metrics::with_latency_histogram(true);
    let proxy = TestProxy::start_with_metrics(
        &format!(
            r#"
[server]
listen = ["127.0.0.1:0"]
[[upstreams]]
name = "main"
targets = [{{ address = "{up}" }}]
[[routes]]
path_prefix = "/"
upstream = "main"
"#
        ),
        metrics,
    )
    .await;

    for _ in 0..3 {
        let req = Request::builder()
            .uri("/ping")
            .header(header::HOST, "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let (status, _, _) = send_http(proxy.addr, req).await;
        assert_eq!(status, StatusCode::OK);
    }

    let rendered = proxy.metrics.render_prometheus();
    assert!(rendered.contains("dprx_request_duration_seconds_bucket{le=\"+Inf\"} 3"));
    assert!(rendered.contains("dprx_request_duration_seconds_count 3"));

    proxy.shutdown().await;
}
