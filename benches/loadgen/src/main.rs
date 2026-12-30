use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use clap::Parser;
use http::{Request, Uri, header};
use http_body_util::{BodyExt, Empty};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

#[derive(Parser)]
#[command(about = "Zero-dependency HTTP/1.1 load generator for dprx benchmarks")]
struct Args {
    /// Target URL (e.g. http://127.0.0.1:8080/small).
    #[arg(short, long)]
    url: Uri,

    /// Number of concurrent client connections.
    #[arg(short, long, default_value_t = 64)]
    connections: usize,

    /// Measurement duration in seconds.
    #[arg(short, long, default_value_t = 15)]
    duration: u64,

    /// Warmup duration in seconds before recording stats.
    #[arg(short, long, default_value_t = 3)]
    warmup: u64,

    /// Worker threads for the load generator.
    #[arg(short, long, default_value_t = 4)]
    threads: usize,

    /// Send `Connection: close` and open a fresh TCP socket per request.
    #[arg(long)]
    close: bool,

    /// Output compact JSON summary.
    #[arg(long)]
    json: bool,
}

/// Compact multi-resolution latency histogram covering 0..10s without sorting.
/// - [0..10_000): 1 us resolution (0..10 ms)
/// - [10_000..19_000): 10 us resolution (10..100 ms)
/// - [19_000..28_900): 1 ms resolution (100 ms..10 s)
/// - `[28_900]`: overflow (>= 10 s)
const HIST_LEN: usize = 28_901;

struct LatencyHist {
    buckets: Vec<u64>,
    count: u64,
}

impl LatencyHist {
    fn new() -> Self {
        Self {
            buckets: vec![0; HIST_LEN],
            count: 0,
        }
    }

    #[inline]
    fn record_us(&mut self, us: u64) {
        let idx = if us < 10_000 {
            us as usize
        } else if us < 100_000 {
            10_000 + ((us - 10_000) / 10) as usize
        } else if us < 10_000_000 {
            19_000 + ((us - 100_000) / 1000) as usize
        } else {
            HIST_LEN - 1
        };
        self.buckets[idx] += 1;
        self.count += 1;
    }

    fn merge(&mut self, other: &LatencyHist) {
        for (dst, src) in self.buckets.iter_mut().zip(other.buckets.iter()) {
            *dst += *src;
        }
        self.count += other.count;
    }

    fn percentile_ms(&self, pct: f64) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let target = ((self.count as f64) * pct / 100.0).ceil().max(1.0) as u64;
        let mut seen = 0u64;
        for (idx, &c) in self.buckets.iter().enumerate() {
            seen += c;
            if seen >= target {
                let us = if idx < 10_000 {
                    idx as f64
                } else if idx < 19_000 {
                    10_000.0 + ((idx - 10_000) as f64) * 10.0
                } else if idx < HIST_LEN - 1 {
                    100_000.0 + ((idx - 19_000) as f64) * 1000.0
                } else {
                    10_000_000.0
                };
                return us / 1000.0;
            }
        }
        0.0
    }
}

struct WorkerStats {
    requests: u64,
    bytes: u64,
    errors: u64,
    hist: LatencyHist,
}

impl WorkerStats {
    fn new() -> Self {
        Self {
            requests: 0,
            bytes: 0,
            errors: 0,
            hist: LatencyHist::new(),
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let host = args.url.host().ok_or("URL missing host")?.to_string();
    let port = args.url.port_u16().unwrap_or(80);
    let addr: SocketAddr = format!("{host}:{port}").parse()?;
    let path = args
        .url
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let host_header = header::HeaderValue::from_str(&format!("{host}:{port}"))?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(args.threads.max(1))
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let recording = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::with_capacity(args.connections);

        for _ in 0..args.connections {
            let path = path.clone();
            let host_header = host_header.clone();
            let recording = Arc::clone(&recording);
            let stop = Arc::clone(&stop);
            let close = args.close;

            handles.push(tokio::spawn(async move {
                run_worker(addr, path, host_header, close, recording, stop).await
            }));
        }

        if args.warmup > 0 {
            tokio::time::sleep(Duration::from_secs(args.warmup)).await;
        }
        let start = Instant::now();
        recording.store(true, Ordering::Release);
        tokio::time::sleep(Duration::from_secs(args.duration)).await;
        stop.store(true, Ordering::Release);
        let elapsed = start.elapsed().as_secs_f64();

        let mut total = WorkerStats::new();
        for h in handles {
            if let Ok(ws) = h.await {
                total.requests += ws.requests;
                total.bytes += ws.bytes;
                total.errors += ws.errors;
                total.hist.merge(&ws.hist);
            }
        }

        let rps = total.requests as f64 / elapsed;
        let mb_s = (total.bytes as f64 / (1024.0 * 1024.0)) / elapsed;
        let p50 = total.hist.percentile_ms(50.0);
        let p95 = total.hist.percentile_ms(95.0);
        let p99 = total.hist.percentile_ms(99.0);
        let p999 = total.hist.percentile_ms(99.9);

        if args.json {
            println!(
                "{{\"rps\":{rps:.1},\"mb_s\":{mb_s:.2},\"requests\":{},\"errors\":{},\"p50_ms\":{p50:.3},\"p95_ms\":{p95:.3},\"p99_ms\":{p99:.3},\"p999_ms\":{p999:.3}}}",
                total.requests, total.errors
            );
        } else {
            println!(
                "Requests: {} in {:.2}s | {:.1} req/s | {:.2} MB/s | errors: {}",
                total.requests, elapsed, rps, mb_s, total.errors
            );
            println!(
                "Latency:  p50={p50:.3}ms  p95={p95:.3}ms  p99={p99:.3}ms  p99.9={p999:.3}ms"
            );
        }

        Ok::<_, Box<dyn std::error::Error>>(())
    })
}

async fn run_worker(
    addr: SocketAddr,
    path: String,
    host_header: header::HeaderValue,
    close: bool,
    recording: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) -> WorkerStats {
    let mut stats = WorkerStats::new();
    let conn_header = if close {
        header::HeaderValue::from_static("close")
    } else {
        header::HeaderValue::from_static("keep-alive")
    };

    let mut sender: Option<hyper::client::conn::http1::SendRequest<Empty<Bytes>>> = None;

    while !stop.load(Ordering::Acquire) {
        if close || sender.is_none() || sender.as_ref().is_some_and(|s| s.is_closed()) {
            let stream = match TcpStream::connect(addr).await {
                Ok(s) => s,
                Err(_) => {
                    if recording.load(Ordering::Relaxed) {
                        stats.errors += 1;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    continue;
                }
            };
            let _ = stream.set_nodelay(true);
            let io = TokioIo::new(stream);
            let (s, conn) = match hyper::client::conn::http1::handshake(io).await {
                Ok(pair) => pair,
                Err(_) => {
                    if recording.load(Ordering::Relaxed) {
                        stats.errors += 1;
                    }
                    continue;
                }
            };
            tokio::spawn(async move {
                let _ = conn.await;
            });
            sender = Some(s);
        }

        let Some(s) = sender.as_mut() else {
            continue;
        };

        let req = match Request::builder()
            .method("GET")
            .uri(&path)
            .header(header::HOST, host_header.clone())
            .header(header::CONNECTION, conn_header.clone())
            .body(Empty::<Bytes>::new())
        {
            Ok(r) => r,
            Err(_) => break,
        };

        let t0 = Instant::now();
        let res = s.send_request(req).await;
        match res {
            Ok(resp) => {
                let status_ok = resp.status().is_success();
                let mut body = resp.into_body();
                let mut body_bytes = 0u64;
                let mut read_ok = true;
                while let Some(frame) = body.frame().await {
                    match frame {
                        Ok(f) => {
                            if let Some(data) = f.data_ref() {
                                body_bytes += data.len() as u64;
                            }
                        }
                        Err(_) => {
                            read_ok = false;
                            break;
                        }
                    }
                }
                if recording.load(Ordering::Relaxed) {
                    if status_ok && read_ok {
                        stats.requests += 1;
                        stats.bytes += body_bytes;
                        stats.hist.record_us(t0.elapsed().as_micros() as u64);
                    } else {
                        stats.errors += 1;
                    }
                }
                if close || !read_ok {
                    sender = None;
                }
            }
            Err(_) => {
                if recording.load(Ordering::Relaxed) {
                    stats.errors += 1;
                }
                sender = None;
            }
        }
    }

    stats
}
