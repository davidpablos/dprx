use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use clap::Parser;
use http::{Response, StatusCode, header};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(about = "Ultra-fast static in-memory HTTP/1.1 upstream for dprx benchmarks")]
struct Args {
    #[arg(short, long, default_value = "127.0.0.1:9001")]
    listen: SocketAddr,

    #[arg(short, long, default_value_t = 2)]
    workers: usize,

    /// Optional backend label returned on /id and in X-Backend header.
    #[arg(long, default_value = "backend")]
    id: String,
}

struct Payloads {
    small: Bytes,
    kb64: Bytes,
    mb1: Bytes,
    ok: Bytes,
    id: Bytes,
    id_header: header::HeaderValue,
}

fn bind_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(4096)?;
    TcpListener::from_std(socket.into())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(args.workers.max(1))
        .enable_all()
        .build()?;

    let id_header = header::HeaderValue::from_str(&args.id)?;
    let payloads = Arc::new(Payloads {
        small: Bytes::from(vec![b'a'; 128]),
        kb64: Bytes::from(vec![b'b'; 64 * 1024]),
        mb1: Bytes::from(vec![b'c'; 1024 * 1024]),
        ok: Bytes::from_static(b"ok\n"),
        id: Bytes::from(format!("{}\n", args.id)),
        id_header,
    });

    rt.block_on(async move {
        let listener = bind_listener(args.listen)?;
        eprintln!("upstream '{}' listening on {}", args.id, args.listen);

        let mut http1 = hyper::server::conn::http1::Builder::new();
        http1.keep_alive(true).pipeline_flush(true);

        loop {
            let (stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => continue,
            };
            let _ = stream.set_nodelay(true);
            let payloads = Arc::clone(&payloads);
            let http1 = http1.clone();

            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: http::Request<Incoming>| {
                    let payloads = Arc::clone(&payloads);
                    async move {
                        let (status, body) = match req.uri().path() {
                            "/" | "/small" | "/lb" => (StatusCode::OK, payloads.small.clone()),
                            "/64k" => (StatusCode::OK, payloads.kb64.clone()),
                            "/1m" => (StatusCode::OK, payloads.mb1.clone()),
                            "/health" => (StatusCode::OK, payloads.ok.clone()),
                            "/id" => (StatusCode::OK, payloads.id.clone()),
                            _ => (StatusCode::NOT_FOUND, Bytes::from_static(b"not found\n")),
                        };

                        let mut resp = Response::new(Full::new(body));
                        *resp.status_mut() = status;
                        resp.headers_mut().insert(
                            header::CONTENT_TYPE,
                            header::HeaderValue::from_static("text/plain"),
                        );
                        resp.headers_mut()
                            .insert("x-backend", payloads.id_header.clone());
                        Ok::<_, Infallible>(resp)
                    }
                });
                let _ = http1.serve_connection(io, svc).await;
            });
        }
    })
}
