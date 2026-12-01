//! Test infrastructure for the SSRF guard: loopback servers that count the connections
//! they accept, and readers for the guard's counters.

#![allow(clippy::unwrap_used)]

use std::{
    convert::Infallible,
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use hyper::{Body, Request, Response, Server, service::make_service_fn};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use vector_lib::event::{BatchNotifier, BatchStatus, Event, LogEvent, MetricValue};

use crate::{
    sinks::VectorSink,
    tls::{MaybeTlsSettings, TlsEnableableConfig},
};

/// Bounds a sink run, so a sink that retries or hangs on a blocked batch fails the test
/// instead of hanging it.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(10);

/// A loopback HTTP server that counts accepted connections and records each request
/// line.
#[derive(Debug)]
pub struct CountingServer {
    accepted: Arc<AtomicUsize>,
    addr: SocketAddr,
    request_lines: Arc<Mutex<Vec<String>>>,
}

impl CountingServer {
    pub async fn spawn() -> Self {
        Self::bind("127.0.0.1:0").await.unwrap()
    }

    pub async fn bind(addr: &str) -> io::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        let addr = listener.local_addr()?;
        let accepted = Arc::new(AtomicUsize::new(0));
        let request_lines = Arc::new(Mutex::new(Vec::new()));

        let (counter, lines) = (Arc::clone(&accepted), Arc::clone(&request_lines));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(answer(Arc::clone(&lines), stream));
            }
        });

        Ok(Self {
            accepted,
            addr,
            request_lines,
        })
    }

    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub const fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn request_lines(&self) -> Vec<String> {
        self.request_lines.lock().unwrap().clone()
    }
}

/// Reads one request and answers it with a 200. The connection is closed afterwards, so a
/// client can never reuse it and skip the dial.
async fn answer(lines: Arc<Mutex<Vec<String>>>, stream: TcpStream) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
        return;
    }
    lines.lock().unwrap().push(line.trim_end().to_owned());

    let mut content_length = 0;
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) if line == "\r\n" => break,
            Ok(_) => {
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
        }
    }
    let mut body = vec![0; content_length];
    if reader.read_exact(&mut body).await.is_err() {
        return;
    }
    let _ = reader
        .into_inner()
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        .await;
}

/// A `CONNECT` proxy on loopback that tunnels each connection to the requested target.
/// Returns the count of accepted connections and the proxy's address.
pub async fn spawn_connect_proxy() -> (Arc<AtomicUsize>, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));

    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(tunnel(stream));
        }
    });

    (accepted, addr)
}

async fn tunnel(stream: TcpStream) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).await.unwrap();
    let mut line = String::new();
    while line != "\r\n" {
        line.clear();
        reader.read_line(&mut line).await.unwrap();
    }
    let target = request_line
        .strip_prefix("CONNECT ")
        .and_then(|rest| rest.split_whitespace().next())
        .expect("a CONNECT request")
        .to_owned();

    // The client sends nothing more until the tunnel is up, so the reader holds no
    // buffered bytes.
    let mut client = reader.into_inner();
    let mut upstream = TcpStream::connect(target).await.unwrap();
    client
        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        .await
        .unwrap();
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

/// Serves 200 over TLS with the test certificate for `localhost`.
pub async fn spawn_tls_server() -> SocketAddr {
    let tls =
        MaybeTlsSettings::from_config(Some(&TlsEnableableConfig::test_config()), true).unwrap();
    let listener = tls.bind(&"127.0.0.1:0".parse().unwrap()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let make_svc = make_service_fn(|_| async {
        Ok::<_, Infallible>(tower::service_fn(|_req: Request<Body>| async {
            Ok::<Response<Body>, Infallible>(Response::new(Body::empty()))
        }))
    });
    tokio::spawn(
        Server::builder(hyper::server::accept::from_stream(listener.accept_stream()))
            .serve(make_svc),
    );
    addr
}

/// A restricted-range predicate that treats loopback as public, so a loopback server
/// stands in for a public endpoint. CI cannot dial a real public address. Everything else
/// keeps the production ranges.
pub fn loopback_is_public(addr: IpAddr) -> bool {
    !addr.is_loopback() && crate::ssrf::is_blocked(addr)
}

/// Sends `event` through `sink` and returns how its batch was finalized.
pub async fn send_event(event: LogEvent, sink: VectorSink) -> BatchStatus {
    let (batch, receiver) = BatchNotifier::new_with_receiver();
    let event = Event::Log(event.with_batch_notifier(&batch));
    drop(batch);
    timeout(RUN_TIMEOUT, sink.run_events([event]))
        .await
        .expect("the sink must finish without retrying")
        .unwrap();
    receiver.await
}

/// The `ssrf_guard_blocked_total` count on this thread's test registry.
pub fn blocked_total() -> f64 {
    counter_total("ssrf_guard_blocked_total")
}

/// The `ssrf_guard_would_block_total` count on this thread's test registry.
pub fn would_block_total() -> f64 {
    counter_total("ssrf_guard_would_block_total")
}

fn counter_total(name: &str) -> f64 {
    vector_lib::metrics::Controller::get()
        .unwrap()
        .capture_metrics()
        .into_iter()
        .filter(|metric| metric.name() == name)
        .map(|metric| match metric.value() {
            MetricValue::Counter { value } => *value,
            value => panic!("unexpected value: {value:?}"),
        })
        .sum()
}
