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

use futures::{FutureExt, Stream, StreamExt};
use hyper::{Body, Request, Response, Server, service::make_service_fn};
use mezmo::MezmoContext;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use vector_lib::event::{BatchNotifier, BatchStatus, Event, LogEvent, MetricValue};

use crate::{
    config::{ProxyConfig, SinkContext},
    http::{HttpClient, HttpError},
    sinks::{Healthcheck, VectorSink},
    test_util::addr::next_addr,
    tls::{MaybeTlsSettings, TlsEnableableConfig},
};

/// Bounds a sink run, so a sink that retries or hangs on a blocked batch fails the test
/// instead of hanging it.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(10);

const OK_REPLY: &str = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

/// A loopback HTTP server that counts accepted connections, records each request line and
/// answers every request with the same reply.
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
        Self::bind_replying(addr, Arc::from(OK_REPLY)).await
    }

    /// A server on `127.0.0.1` that redirects every request to `location`.
    pub async fn redirecting(location: &str) -> Self {
        let reply = format!(
            "HTTP/1.1 302 Found\r\nlocation: {location}\r\n\
             content-length: 0\r\nconnection: close\r\n\r\n"
        );
        Self::bind_replying("127.0.0.1:0", Arc::from(reply))
            .await
            .unwrap()
    }

    async fn bind_replying(addr: &str, reply: Arc<str>) -> io::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        let addr = listener.local_addr()?;
        let accepted = Arc::new(AtomicUsize::new(0));
        let request_lines = Arc::new(Mutex::new(Vec::new()));

        let (counter, lines) = (Arc::clone(&accepted), Arc::clone(&request_lines));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(answer(Arc::clone(&lines), Arc::clone(&reply), stream));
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

/// Reads one request and answers it with `reply`. The connection is closed afterwards, so a
/// client can never reuse it and skip the dial.
async fn answer(lines: Arc<Mutex<Vec<String>>>, reply: Arc<str>, stream: TcpStream) {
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
    let _ = reader.into_inner().write_all(reply.as_bytes()).await;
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
pub async fn send_event(event: impl Into<Event>, sink: VectorSink) -> BatchStatus {
    let (batch, receiver) = BatchNotifier::new_with_receiver();
    let event = event.into().with_batch_notifier(&batch);
    drop(batch);
    timeout(RUN_TIMEOUT, sink.run_events([event]))
        .await
        .expect("the sink must finish without retrying")
        .unwrap();
    receiver.await
}

/// A sink context whose user logs are tagged with `component`.
///
/// User logs go through one process-wide broadcast, so every test passes its own
/// `component` and never matches another test's log.
pub fn sink_context(component: &str, sink_type: &str) -> SinkContext {
    let id = format!("v1:{sink_type}:sink:{component}:pipeline_1:account_1");
    SinkContext {
        mezmo_ctx: Some(MezmoContext::try_from(id).unwrap()),
        ..SinkContext::default()
    }
}

/// A proxy configuration that sends both HTTP and HTTPS traffic through `proxy`.
pub fn proxy_config(proxy: &str) -> ProxyConfig {
    ProxyConfig {
        http: Some(proxy.to_owned()),
        https: Some(proxy.to_owned()),
        ..ProxyConfig::default()
    }
}

/// Waits for a user log from `component` whose message contains `expected`.
///
/// Sinks wrap the guard's error in their own text, so most callers match a part of it.
pub async fn expect_user_log(
    component: &str,
    expected: &str,
    logs: impl Stream<Item = LogEvent> + Unpin,
) {
    let found = wait_for_user_log(component, |message| message.contains(expected), logs).await;
    assert!(
        found,
        "no user log from {component} containing {expected:?}"
    );
}

/// Waits for a user log from `component` whose message is exactly `expected`.
pub async fn expect_exact_user_log(
    component: &str,
    expected: &str,
    logs: impl Stream<Item = LogEvent> + Unpin,
) {
    let found = wait_for_user_log(component, |message| message == expected, logs).await;
    assert!(found, "no user log from {component} equal to {expected:?}");
}

/// Whether a user log from `component` whose message satisfies `is_match` arrives within
/// [`RUN_TIMEOUT`].
async fn wait_for_user_log(
    component: &str,
    is_match: impl Fn(&str) -> bool,
    mut logs: impl Stream<Item = LogEvent> + Unpin,
) -> bool {
    let found = timeout(RUN_TIMEOUT, async {
        while let Some(log) = logs.next().await {
            if is_from(&log, component)
                && log
                    .get_message()
                    .and_then(|message| message.as_str())
                    .is_some_and(|message| is_match(&message))
            {
                return true;
            }
        }
        false
    })
    .await;
    matches!(found, Ok(true))
}

/// The messages of the user logs from `component` already delivered to `logs`.
///
/// A sink sends its user logs before its batch is finalized, so once [`send_event`]
/// returns, every log the batch caused is here.
pub fn pending_user_logs(
    component: &str,
    mut logs: impl Stream<Item = LogEvent> + Unpin,
) -> Vec<String> {
    // Unconstrained, so tokio's coop budget cannot end the drain early and let a
    // negative assertion pass without seeing every queued log.
    std::iter::from_fn(|| {
        tokio::task::unconstrained(logs.next())
            .now_or_never()
            .flatten()
    })
    .filter(|log| is_from(log, component))
    .map(|log| {
        log.get_message()
            .map(|message| message.to_string_lossy().into_owned())
            .unwrap_or_default()
    })
    .collect()
}

fn is_from(log: &LogEvent, component: &str) -> bool {
    log.get("meta.mezmo.component_id")
        .and_then(|id| id.as_str())
        .is_some_and(|id| id == component)
}

/// Asserts that `healthcheck` fails because the guard blocked its connection to `host`.
pub async fn expect_health_check_blocked(healthcheck: Healthcheck, host: &str) {
    let error = timeout(RUN_TIMEOUT, healthcheck)
        .await
        .expect("the health check must finish")
        .expect_err("the health check must be blocked");

    assert_eq!(
        error.to_string(),
        format!("Blocked request to restricted address: {host}")
    );
}

/// A `CallRequest` error from a real connection attempt to a port nobody listens on.
pub async fn call_request_error() -> HttpError {
    let (_guard, addr) = next_addr();
    let request = Request::get(format!("http://{addr}/"))
        .body(Body::empty())
        .unwrap();
    let error = HttpClient::new(None, &ProxyConfig::default())
        .unwrap()
        .send(request)
        .await
        .expect_err("nothing listens on the reserved port");
    assert!(matches!(error, HttpError::CallRequest { .. }), "{error:?}");
    error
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
