//! The SSRF guard as the sink applies it. Tests run without the deployment switch, so a
//! sink that does not opt out is guarded in `Enforce` mode.

#![allow(clippy::unwrap_used)]

use futures::StreamExt;
use mezmo::MezmoContext;
use tokio::time::timeout;
use vector_lib::event::{BatchStatus, LogEvent};

use super::config::OpentelemetrySinkConfig;
use crate::{
    config::{ProxyConfig, SinkConfig, SinkContext},
    http::HttpClient,
    mezmo::user_trace::UserLogSubscription,
    sinks::{VectorSink, util::test::load_sink},
    ssrf::{GuardMode, GuardedResolver},
    test_util::ssrf::{
        CountingServer, RUN_TIMEOUT, blocked_total, loopback_is_public, send_event,
        would_block_total,
    },
};

fn config(endpoint: &str) -> OpentelemetrySinkConfig {
    config_with(endpoint, "")
}

fn config_with(endpoint: &str, extra: &str) -> OpentelemetrySinkConfig {
    let (config, _) = load_sink::<OpentelemetrySinkConfig>(&format!(
        r#"
        endpoint = "{endpoint}"
        {extra}
        "#
    ))
    .unwrap();
    config
}

/// A sink context whose user logs are tagged with `component`.
fn context(component: &str) -> SinkContext {
    let id = format!("v1:mezmo_opentelemetry:sink:{component}:pipeline_1:account_1");
    SinkContext {
        mezmo_ctx: Some(MezmoContext::try_from(id).unwrap()),
        ..SinkContext::default()
    }
}

/// A native OpenTelemetry log record.
fn log_event() -> LogEvent {
    let mut event = LogEvent::default();
    event.insert("message.type", "log");
    event.insert("message.record.body", "hello");
    event
}

async fn send_log(sink: VectorSink) -> BatchStatus {
    send_event(log_event(), sink).await
}

/// Asserts that a log sent through a sink built from `config` is rejected, and that the
/// user sees why.
async fn assert_blocked(config: OpentelemetrySinkConfig, cx: SinkContext, host: &str) {
    let component = cx.mezmo_ctx.as_ref().unwrap().component_id().to_owned();
    let mut logs = UserLogSubscription::subscribe().into_stream();
    let (sink, _) = config.build(cx).await.unwrap();

    assert_eq!(send_log(sink).await, BatchStatus::Rejected, "{host}");

    let expected = format!("HTTP request error: Blocked request to restricted address: {host}");
    let found = timeout(RUN_TIMEOUT, async {
        while let Some(log) = logs.next().await {
            let from_component = log
                .get("meta.mezmo.component_id")
                .and_then(|id| id.as_str())
                .is_some_and(|id| id == component);
            let message = log.get_message().and_then(|message| message.as_str());
            if from_component && message.is_some_and(|message| message == expected) {
                return true;
            }
        }
        false
    })
    .await;
    assert!(matches!(found, Ok(true)), "no user log {expected:?}");
}

#[test]
fn allow_internal_destinations_defaults_to_false() {
    assert!(!config("https://example.com").allow_internal_destinations);
}

#[tokio::test]
async fn blocks_loopback_ip_literal() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}", server.port());

    assert_blocked(config(&endpoint), context("otel-literal"), "127.0.0.1").await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn blocks_name_resolving_to_loopback() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://localhost:{}", server.port());

    assert_blocked(config(&endpoint), context("otel-name"), "localhost").await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn blocks_other_restricted_spellings() {
    let server = CountingServer::spawn().await;

    for (index, host) in [
        "2130706433",
        "127.1",
        "[::ffff:127.0.0.1]",
        "[::ffff:169.254.169.254]",
        "0.0.0.0",
    ]
    .into_iter()
    .enumerate()
    {
        let endpoint = format!("http://{host}:{}", server.port());
        let cx = context(&format!("otel-spelling-{index}"));
        assert_blocked(config(&endpoint), cx, host).await;
    }
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn blocks_loopback_proxy() {
    let proxy = CountingServer::spawn().await;
    let proxy_uri = format!("http://{}", proxy.addr());
    let cx = SinkContext {
        proxy: ProxyConfig {
            http: Some(proxy_uri.clone()),
            https: Some(proxy_uri),
            ..ProxyConfig::default()
        },
        ..context("otel-proxy")
    };

    assert_blocked(config("http://example.com"), cx, "127.0.0.1").await;
    assert_eq!(proxy.accepted(), 0);
}

#[tokio::test]
async fn delivers_to_public_destination() {
    let server = CountingServer::spawn().await;
    let resolver = GuardedResolver::new(GuardMode::Enforce).with_predicate(loopback_is_public);
    let client = HttpClient::new_with_resolver(None, &ProxyConfig::default(), resolver).unwrap();
    let endpoint = format!("http://localhost:{}", server.port());
    let (sink, _) = config(&endpoint)
        .build_with_client(client, SinkContext::default())
        .await
        .unwrap();

    assert_eq!(send_log(sink).await, BatchStatus::Delivered);
    assert_eq!(server.accepted(), 1);
}

#[tokio::test]
async fn shadow_mode_delivers_and_reports_would_be_block() {
    vector_lib::metrics::init_test();
    let server = CountingServer::spawn().await;
    let client = HttpClient::new_with_resolver(
        None,
        &ProxyConfig::default(),
        GuardedResolver::new(GuardMode::Shadow),
    )
    .unwrap();
    let endpoint = format!("http://127.0.0.1:{}", server.port());
    let (sink, _) = config(&endpoint)
        .build_with_client(client, SinkContext::default())
        .await
        .unwrap();

    assert_eq!(send_log(sink).await, BatchStatus::Delivered);
    assert_eq!(server.accepted(), 1);
    assert_eq!(would_block_total(), 1.0);
    assert_eq!(blocked_total(), 0.0);
}

#[tokio::test]
async fn allow_internal_destinations_delivers_to_loopback() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}", server.port());
    let config = config_with(&endpoint, "allow_internal_destinations = true");
    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    assert_eq!(send_log(sink).await, BatchStatus::Delivered);
    assert_eq!(server.accepted(), 1);
}
