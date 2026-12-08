//! The SSRF guard as the sink applies it. Tests run without the deployment switch, so a
//! sink that does not opt out is guarded in `Enforce` mode.

#![allow(clippy::unwrap_used)]

use vector_lib::event::{BatchStatus, Metric, MetricKind, MetricValue};

use super::config::RemoteWriteConfig;
use crate::{
    config::{SinkConfig, SinkContext},
    mezmo::user_trace::UserLogSubscription,
    sinks::util::test::load_sink,
    test_util::ssrf::{
        CountingServer, blocked_total, expect_health_check_blocked, expect_user_log, proxy_config,
        send_event, sink_context,
    },
};

const BLOCKED: &str = "Blocked request to restricted address";

fn config(endpoint: &str) -> RemoteWriteConfig {
    config_with(endpoint, "")
}

fn config_with(endpoint: &str, extra: &str) -> RemoteWriteConfig {
    let (config, _) = load_sink::<RemoteWriteConfig>(&format!(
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
    sink_context(component, "prometheus_remote_write")
}

fn gauge() -> Metric {
    Metric::new(
        "gauge",
        MetricKind::Absolute,
        MetricValue::Gauge { value: 1.0 },
    )
}

/// Asserts that a metric sent through a sink built from `config` is rejected as blocked,
/// and that the user log names `host`.
async fn assert_blocked(config: RemoteWriteConfig, cx: SinkContext, host: &str) {
    let component = cx.mezmo_ctx.as_ref().unwrap().component_id().to_owned();
    let logs = UserLogSubscription::subscribe().into_stream();
    let (sink, _) = config.build(cx).await.unwrap();

    assert_eq!(
        send_event(gauge(), sink).await,
        BatchStatus::Rejected,
        "{host}"
    );
    expect_user_log(&component, &format!("{BLOCKED}: {host}"), logs).await;
}

#[test]
fn allow_internal_destinations_defaults_to_false() {
    assert!(!config("https://example.com/write").allow_internal_destinations);
}

#[tokio::test]
async fn blocks_loopback_ip_literal() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}/write", server.port());

    assert_blocked(
        config(&endpoint),
        context("prometheus_remote_write-loopback-literal"),
        "127.0.0.1",
    )
    .await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn blocks_name_resolving_to_loopback() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://localhost:{}/write", server.port());

    assert_blocked(
        config(&endpoint),
        context("prometheus_remote_write-loopback-name"),
        "localhost",
    )
    .await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn health_check_blocks_loopback_ip_literal() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}/write", server.port());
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
    let endpoint = format!("http://localhost:{}/write", server.port());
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
    let endpoint = format!("http://localhost:{}/write", server.port());
    let config = config_with(
        &endpoint,
        r#"
        request.retry_attempts = 10
        request.retry_initial_backoff_secs = 60
        request.retry_jitter_mode = "None"
        request.retry_max_duration_secs = 60
        "#,
    );

    assert_blocked(
        config,
        context("prometheus_remote_write-no-retry"),
        "localhost",
    )
    .await;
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
        ..context("prometheus_remote_write-proxy")
    };

    assert_blocked(config("http://example.com/write"), cx, "127.0.0.1").await;
    assert_eq!(proxy.accepted(), 0);
}

#[tokio::test]
async fn allow_internal_destinations_delivers_to_loopback() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}/write", server.port());
    let config = config_with(&endpoint, "allow_internal_destinations = true");
    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    assert_eq!(send_event(gauge(), sink).await, BatchStatus::Delivered);
    assert!(server.accepted() >= 1);
}
