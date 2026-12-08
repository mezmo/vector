//! The SSRF guard as the sink applies it. Tests run without the deployment switch, so a
//! sink that does not opt out is guarded in `Enforce` mode. Indexer acknowledgements are
//! left at their default (enabled), as pipeline-service does, so the ack client that
//! shares the sink's HTTP client is built too, and its queries are guarded as well.

#![allow(clippy::unwrap_used)]

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures::FutureExt;
use serde_json::json;
use vector_lib::event::{BatchStatus, LogEvent};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use super::config::HecLogsSinkConfig;
use crate::{
    config::{ProxyConfig, SinkConfig, SinkContext},
    http::HttpClient,
    mezmo::user_trace::UserLogSubscription,
    sinks::util::test::load_sink,
    ssrf::{GuardMode, GuardedResolver},
    test_util::ssrf::{
        CountingServer, blocked_total, expect_health_check_blocked, expect_user_log,
        loopback_is_public, proxy_config, send_event, sink_context,
    },
};

const BLOCKED: &str = "Blocked request to restricted address";

fn config(endpoint: &str) -> HecLogsSinkConfig {
    config_with(endpoint, "")
}

fn config_with(endpoint: &str, extra: &str) -> HecLogsSinkConfig {
    let (config, _) = load_sink::<HecLogsSinkConfig>(&format!(
        r#"
        endpoint = "{endpoint}"
        default_token = "token"
        encoding.codec = "json"
        {extra}
        "#
    ))
    .unwrap();
    config
}

/// A sink context whose user logs are tagged with `component`.
fn context(component: &str) -> SinkContext {
    sink_context(component, "splunk_hec_logs")
}

/// Asserts that an event sent through a sink built from `config` is rejected as blocked,
/// and that the user log names `host`.
async fn assert_blocked(config: HecLogsSinkConfig, cx: SinkContext, host: &str) {
    let component = cx.mezmo_ctx.as_ref().unwrap().component_id().to_owned();
    let logs = UserLogSubscription::subscribe().into_stream();
    let (sink, _) = config.build(cx).await.unwrap();

    assert_eq!(
        send_event(LogEvent::from("hello"), sink).await,
        BatchStatus::Rejected,
        "{host}"
    );
    expect_user_log(&component, &format!("{BLOCKED}: {host}"), logs).await;
}

#[test]
fn allow_internal_destinations_defaults_to_false() {
    assert!(!config("https://example.com").allow_internal_destinations);
}

#[tokio::test]
async fn blocks_loopback_ip_literal() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}", server.port());

    assert_blocked(
        config(&endpoint),
        context("splunk_hec_logs-loopback-literal"),
        "127.0.0.1",
    )
    .await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn blocks_name_resolving_to_loopback() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://localhost:{}", server.port());

    assert_blocked(
        config(&endpoint),
        context("splunk_hec_logs-loopback-name"),
        "localhost",
    )
    .await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn health_check_blocks_loopback_ip_literal() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}", server.port());
    let (_sink, healthcheck) = config(&endpoint)
        .build(SinkContext::default())
        .await
        .unwrap();

    expect_health_check_blocked(healthcheck, "127.0.0.1").await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn health_check_blocks_name_resolving_to_loopback() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://localhost:{}", server.port());
    let (_sink, healthcheck) = config(&endpoint)
        .build(SinkContext::default())
        .await
        .unwrap();

    expect_health_check_blocked(healthcheck, "localhost").await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn does_not_retry_blocked_batch() {
    vector_lib::metrics::init_test();

    // A name, so the block comes from the resolver rather than the literal pre-check.
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://localhost:{}", server.port());
    let config = config_with(
        &endpoint,
        r#"
        request.retry_attempts = 10
        request.retry_initial_backoff_secs = 60
        request.retry_jitter_mode = "None"
        request.retry_max_duration_secs = 60
        "#,
    );

    assert_blocked(config, context("splunk_hec_logs-no-retry"), "localhost").await;
    // A retry would wait the full backoff and outlive the run timeout, and would count
    // a second block.
    assert_eq!(blocked_total(), 1.0);
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn blocks_loopback_proxy() {
    let proxy = CountingServer::spawn().await;
    let cx = SinkContext {
        proxy: proxy_config(&format!("http://{}", proxy.addr())),
        ..context("splunk_hec_logs-proxy")
    };

    assert_blocked(config("http://example.com"), cx, "127.0.0.1").await;
    assert_eq!(proxy.accepted(), 0);
}

#[tokio::test]
async fn allow_internal_destinations_delivers_to_loopback() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}", server.port());
    let config = config_with(&endpoint, "allow_internal_destinations = true");
    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    assert_eq!(
        send_event(LogEvent::from("hello"), sink).await,
        BatchStatus::Delivered
    );
    assert!(server.accepted() >= 1);
}

#[tokio::test]
async fn ack_query_blocks_restricted_address() {
    vector_lib::metrics::init_test();

    // The server closes each connection, so the ack query dials again instead of reusing
    // the delivery's connection. In production a pooled keep-alive connection to the
    // public address would hide the rebind until it idles out.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/services/collector/event"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("connection", "close")
                .set_body_json(json!({"ackId": 0, "code": 0, "text": "Success"})),
        )
        .mount(&server)
        .await;
    let port = server.address().port();

    // The endpoint's name rebinds to a private address after the delivery, so only the
    // ack query is blocked. Loopback stands in for the public address.
    let lookups = Arc::new(AtomicUsize::new(0));
    let resolver = GuardedResolver::new(GuardMode::Enforce)
        .with_predicate(loopback_is_public)
        .with_resolve(move |_name| {
            let ip = if lookups.fetch_add(1, Ordering::SeqCst) == 0 {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))
            };
            futures::future::ready(Ok(vec![SocketAddr::new(ip, port)])).boxed()
        });
    let client = HttpClient::new_with_resolver(None, &ProxyConfig::default(), resolver).unwrap();
    // A retried query would run once a second for 30 seconds and outlive the run timeout.
    let config = config_with(
        &format!("http://splunk.test:{port}"),
        r#"
        acknowledgements.query_interval = 1
        acknowledgements.retry_limit = 30
        "#,
    );
    let cx = context("splunk_hec_logs-ack-blocked");
    let component = cx.mezmo_ctx.as_ref().unwrap().component_id().to_owned();
    let logs = UserLogSubscription::subscribe().into_stream();
    let sink = config.build_processor(client, cx).unwrap();

    // A blocked ack query rejects the ack at once rather than retrying it.
    assert_eq!(
        send_event(LogEvent::from("hello"), sink).await,
        BatchStatus::Rejected
    );
    expect_user_log(&component, &format!("{BLOCKED}: splunk.test"), logs).await;
    assert_eq!(blocked_total(), 1.0);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
