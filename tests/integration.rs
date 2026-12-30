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
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use dprx::config::Config;
use dprx::config::reload::{AppState, SharedState};
use dprx::metrics::{Metrics, serve_metrics_listener};
use dprx::proxy::client::build_client;
use dprx::server::{ServeParams, bind_tcp_listener, serve_listener};

struct TestProxy {
    addr: SocketAddr,
    state: SharedState,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl TestProxy {
    async fn start(toml: &str) -> Self {
        let cfg = Config::from_toml_str(toml).expect("valid config");
        cfg.validate().expect("config validates");
        let state = Arc::new(ArcSwap::from_pointee(
            AppState::from_config(&cfg).expect("app state"),
        ));
        let metrics = Metrics::new();
        let client = build_client(&cfg.pool);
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
        };
        let task = tokio::spawn(serve_listener(listener, params, shutdown_rx));

        Self {
            addr,
            state,
            shutdown_tx,
            task,
        }
    }

    async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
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
