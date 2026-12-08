//! The SSRF guard as the sink applies it. Tests run without the deployment switch, so a
//! sink that does not opt out is guarded in `Enforce` mode.

#![allow(clippy::unwrap_used)]

use vector_lib::event::{BatchStatus, LogEvent};

use super::{ElasticsearchCommon, ElasticsearchConfig, retry::ElasticsearchRetryLogic};
use crate::{
    config::{SinkConfig, SinkContext},
    http::HttpError,
    mezmo::user_trace::UserLogSubscription,
    sinks::util::{retries::RetryLogic, test::load_sink},
    test_util::ssrf::{
        CountingServer, blocked_total, call_request_error, expect_health_check_blocked,
        expect_user_log, proxy_config, send_event, sink_context,
    },
};

const BLOCKED: &str = "Blocked request to restricted address";

/// A sink with a fixed API version, so building it does not probe the endpoint.
fn config(endpoint: &str) -> ElasticsearchConfig {
    config_with(endpoint, r#"api_version = "v8""#)
}

fn config_with(endpoint: &str, extra: &str) -> ElasticsearchConfig {
    let (config, _) = load_sink::<ElasticsearchConfig>(&format!(
        r#"
        endpoints = ["{endpoint}"]
        {extra}
        "#
    ))
    .unwrap();
    config
}

/// A sink context whose user logs are tagged with `component`.
fn context(component: &str) -> SinkContext {
    sink_context(component, "elasticsearch")
}

/// Asserts that an event sent through a sink built from `config` is rejected as blocked,
/// and that the user log names `host`.
async fn assert_blocked(config: ElasticsearchConfig, cx: SinkContext, host: &str) {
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
        context("elasticsearch-loopback-literal"),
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
        context("elasticsearch-loopback-name"),
        "localhost",
    )
    .await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn blocks_other_restricted_spellings() {
    let server = CountingServer::spawn().await;

    for (index, host) in [
        "[::ffff:127.0.0.1]",
        "[::ffff:169.254.169.254]",
        "0.0.0.0",
        "127.1",
    ]
    .into_iter()
    .enumerate()
    {
        let endpoint = format!("http://{host}:{}", server.port());
        let cx = context(&format!("elasticsearch-spelling-{index}"));
        assert_blocked(config(&endpoint), cx, host).await;
    }
    assert_eq!(server.accepted(), 0);

    // Some CI hosts have no IPv6 loopback; there is nothing more to test there.
    let Ok(server) = CountingServer::bind("[::1]:0").await else {
        return;
    };
    let endpoint = format!("http://[::1]:{}", server.port());
    let cx = context("elasticsearch-spelling-v6");
    assert_blocked(config(&endpoint), cx, "[::1]").await;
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
        api_version = "v8"
        request.retry_attempts = 10
        request.retry_initial_backoff_secs = 60
        request.retry_jitter_mode = "None"
        request.retry_max_duration_secs = 60
        "#,
    );

    assert_blocked(config, context("elasticsearch-no-retry"), "localhost").await;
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
        ..context("elasticsearch-proxy")
    };

    assert_blocked(config("http://example.com"), cx, "127.0.0.1").await;
    assert_eq!(proxy.accepted(), 0);
}

#[tokio::test]
async fn allow_internal_destinations_delivers_to_loopback() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}", server.port());
    let config = config_with(
        &endpoint,
        r#"
        api_version = "v8"
        allow_internal_destinations = true
        "#,
    );
    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    assert_eq!(
        send_event(LogEvent::from("hello"), sink).await,
        BatchStatus::Delivered
    );
    assert!(server.accepted() >= 1);
}

#[tokio::test]
async fn version_probe_blocks_loopback() {
    // With `api_version` left at auto, parsing the config probes the endpoint for its
    // version. A blocked probe falls back to an assumed version.
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}", server.port());

    ElasticsearchCommon::parse_single(&config_with(&endpoint, ""))
        .await
        .unwrap();
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn version_probe_reaches_loopback_when_allowed() {
    let server = CountingServer::spawn().await;
    let endpoint = format!("http://127.0.0.1:{}", server.port());
    let config = config_with(&endpoint, "allow_internal_destinations = true");

    ElasticsearchCommon::parse_single(&config).await.unwrap();
    assert!(server.accepted() >= 1);
}

#[tokio::test]
async fn retry_logic_does_not_retry_blocked_address() {
    let logic = ElasticsearchRetryLogic {
        retry_partial: false,
    };
    let blocked = HttpError::BlockedAddress {
        host: "127.0.0.1".to_owned(),
    };

    assert!(!logic.is_retriable_error(&blocked));
    assert!(logic.is_retriable_error(&call_request_error().await));
}
