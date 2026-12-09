//! The SSRF guard as the sink applies it. Tests run without the deployment switch, so a
//! sink that does not opt out is guarded in `Enforce` mode.

#![allow(clippy::unwrap_used)]

use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use azure_core::error::ErrorKind;
use azure_storage_blob::BlobContainerClient;
use futures::{FutureExt, future::BoxFuture};
use hyper::client::connect::dns::Name;
use tokio::time::{sleep, timeout};
use vector_lib::event::{BatchStatus, LogEvent};

use super::{
    config::AzureBlobSinkConfig,
    file_consolidator_async::{FileConsolidationConfig, FileConsolidatorAsync},
};
use crate::{
    config::{ProxyConfig, SinkConfig, SinkContext},
    mezmo::user_trace::UserLogSubscription,
    sinks::{
        azure_common::config::{build_client, build_client_with_resolver, build_healthcheck},
        util::test::load_sink,
    },
    ssrf::{GuardMode, GuardedResolver},
    test_util::ssrf::{
        CountingServer, RUN_TIMEOUT, blocked_total, expect_health_check_blocked, expect_user_log,
        loopback_is_public, proxy_config, send_event, sink_context, would_block_total,
    },
};

const BLOCKED: &str = "Blocked request to restricted address";

fn config(connection_string: &str) -> AzureBlobSinkConfig {
    config_with(connection_string, "")
}

fn config_with(connection_string: &str, extra: &str) -> AzureBlobSinkConfig {
    let (config, _) = load_sink::<AzureBlobSinkConfig>(&format!(
        r#"
        connection_string = "{connection_string}"
        container_name = "logs"
        encoding.codec = "text"
        compression = "none"
        {extra}
        "#
    ))
    .unwrap();
    config
}

/// An anonymous connection string whose blob endpoint is `http://{host}:{port}/acct`.
/// Anonymous, so no account key has to be valid base64.
fn endpoint(host: &str, port: u16) -> String {
    format!("BlobEndpoint=http://{host}:{port}/acct")
}

/// A sink context whose user logs are tagged with `component`.
fn context(component: &str) -> SinkContext {
    sink_context(component, "azure_blob")
}

/// A client for `connection_string` on `resolver`, with no proxy.
fn client(connection_string: &str, resolver: GuardedResolver) -> Arc<BlobContainerClient> {
    build_client_with_resolver(
        connection_string.to_owned(),
        "logs".to_owned(),
        &ProxyConfig::default(),
        resolver,
    )
    .unwrap()
}

/// A resolver lookup that answers every name with `addr`.
fn resolve_to(
    addr: SocketAddr,
) -> impl Fn(Name) -> BoxFuture<'static, io::Result<Vec<SocketAddr>>> + Send + Sync + 'static {
    move |_name| futures::future::ready(Ok(vec![addr])).boxed()
}

/// Asserts that an event sent through a sink built from `config` is rejected as blocked,
/// and that the user log names `host`.
async fn assert_blocked(config: AzureBlobSinkConfig, cx: SinkContext, host: &str) {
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

/// [`assert_blocked`] for a sink built on `client`.
async fn assert_client_blocked(client: Arc<BlobContainerClient>, cx: SinkContext, host: &str) {
    let component = cx.mezmo_ctx.as_ref().unwrap().component_id().to_owned();
    let logs = UserLogSubscription::subscribe().into_stream();
    let sink = config(&endpoint("unused.test", 1))
        .build_processor(Some(client), cx, GuardMode::Enforce)
        .unwrap();

    assert_eq!(
        send_event(LogEvent::from("hello"), sink).await,
        BatchStatus::Rejected,
        "{host}"
    );
    expect_user_log(&component, &format!("{BLOCKED}: {host}"), logs).await;
}

/// A file consolidator for `connection_string` that runs at once, then every minute.
fn consolidator(
    connection_string: &str,
    guard_mode: GuardMode,
    proxy: ProxyConfig,
) -> FileConsolidatorAsync {
    FileConsolidatorAsync::new(
        Some(connection_string.to_owned().into()),
        "logs".to_owned(),
        FileConsolidationConfig {
            enabled: true,
            process_every_ms: 60_000,
            ..FileConsolidationConfig::default()
        },
        guard_mode,
        proxy,
    )
}

/// Asserts that file consolidation for `connection_string` in `Enforce` mode is blocked.
/// The block counter is shared by every case in a test, so it is read against a baseline.
async fn assert_consolidation_blocked(connection_string: &str) {
    let before = blocked_total();
    let mut blocked = consolidator(
        connection_string,
        GuardMode::Enforce,
        ProxyConfig::default(),
    );

    assert!(blocked.start());
    let reached = wait_until(|| blocked_total() >= before + 1.0).await;
    blocked.stop();
    assert!(reached, "{connection_string}");
}

/// Polls `condition` until it holds or [`RUN_TIMEOUT`] passes. Sleeps on the runtime, so
/// tasks spawned on this thread keep running in between.
async fn wait_until(condition: impl Fn() -> bool) -> bool {
    timeout(RUN_TIMEOUT, async {
        while !condition() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_ok()
}

#[test]
fn allow_internal_destinations_defaults_to_false() {
    assert!(!config(&endpoint("example.com", 443)).allow_internal_destinations);
}

#[tokio::test]
async fn blocks_restricted_ip_literals() {
    let server = CountingServer::spawn().await;
    // `url` normalizes every IPv4 spelling to dotted quads and writes IPv6 as hex groups,
    // so the user log names the normalized host.
    let cases = [
        ("127.0.0.1", "127.0.0.1"),
        ("0.0.0.0", "0.0.0.0"),
        ("2130706433", "127.0.0.1"),
        ("127.1", "127.0.0.1"),
        ("0x7f.1", "127.0.0.1"),
        ("[::ffff:127.0.0.1]", "[::ffff:7f00:1]"),
    ];

    for (index, (literal, host)) in cases.into_iter().enumerate() {
        assert_blocked(
            config(&endpoint(literal, server.port())),
            context(&format!("azure_blob-literal-{index}")),
            host,
        )
        .await;
    }
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn blocks_ipv6_loopback_literal() {
    // The literal is blocked before dialing, so the rejection holds on a host without an
    // IPv6 loopback. There a `127.0.0.1` port stands in, which nothing serves on `[::1]`.
    let ipv6 = CountingServer::bind("[::1]:0").await.ok();
    let ipv4 = CountingServer::spawn().await;
    let port = ipv6.as_ref().map_or(ipv4.port(), CountingServer::port);

    assert_blocked(
        config(&endpoint("[::1]", port)),
        context("azure_blob-ipv6-loopback"),
        "[::1]",
    )
    .await;
    if let Some(server) = ipv6 {
        assert_eq!(server.accepted(), 0);
    }
}

#[tokio::test]
async fn blocks_name_resolving_to_loopback() {
    let server = CountingServer::spawn().await;

    assert_blocked(
        config(&endpoint("localhost", server.port())),
        context("azure_blob-loopback-name"),
        "localhost",
    )
    .await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn health_check_blocks_loopback_ip_literal() {
    let component = "azure_blob-health-check";
    let server = CountingServer::spawn().await;
    let logs = UserLogSubscription::subscribe().into_stream();
    let (_sink, healthcheck) = config(&endpoint("127.0.0.1", server.port()))
        .build(context(component))
        .await
        .unwrap();

    expect_health_check_blocked(healthcheck, "127.0.0.1").await;
    expect_user_log(component, &format!("{BLOCKED}: 127.0.0.1"), logs).await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn health_check_blocks_account_endpoint_resolving_to_restricted_address() {
    let server = CountingServer::spawn().await;
    let connection_string = format!(
        "DefaultEndpointsProtocol=http;AccountName=acct;EndpointSuffix=internal.test:{}",
        server.port()
    );
    let resolver = GuardedResolver::new(GuardMode::Enforce).with_resolve(resolve_to(server.addr()));
    let healthcheck = build_healthcheck(
        "logs".to_owned(),
        Some(client(&connection_string, resolver)),
        SinkContext::default(),
    )
    .unwrap();

    expect_health_check_blocked(healthcheck, "acct.blob.internal.test").await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn health_check_blocks_name_resolving_to_loopback() {
    let server = CountingServer::spawn().await;
    let (_sink, healthcheck) = config(&endpoint("localhost", server.port()))
        .build(SinkContext::default())
        .await
        .unwrap();

    expect_health_check_blocked(healthcheck, "localhost").await;
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn blocks_account_endpoint_resolving_to_restricted_address() {
    vector_lib::metrics::init_test();
    let server = CountingServer::spawn().await;
    let connection_string = format!(
        "DefaultEndpointsProtocol=http;AccountName=acct;EndpointSuffix=internal.test:{}",
        server.port()
    );
    let resolver =
        || GuardedResolver::new(GuardMode::Enforce).with_resolve(resolve_to(server.addr()));

    assert_client_blocked(
        client(&connection_string, resolver()),
        context("azure_blob-account-endpoint"),
        "acct.blob.internal.test",
    )
    .await;
    assert!(blocked_total() >= 1.0);
    assert_eq!(server.accepted(), 0);

    let open = GuardedResolver::new(GuardMode::Off).with_resolve(resolve_to(server.addr()));
    build_healthcheck(
        "logs".to_owned(),
        Some(client(&connection_string, open)),
        SinkContext::default(),
    )
    .unwrap()
    .await
    .unwrap();
    assert!(server.accepted() >= 1);
}

#[tokio::test]
async fn blob_endpoint_key_is_case_insensitive() {
    let server = CountingServer::spawn().await;
    let port = server.port();

    for (index, key) in ["blobendpoint", "BLOBENDPOINT"].into_iter().enumerate() {
        assert_blocked(
            config(&format!("{key}=http://127.0.0.1:{port}/acct")),
            context(&format!("azure_blob-endpoint-key-{index}")),
            "127.0.0.1",
        )
        .await;
    }
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn blocks_development_storage() {
    // The default endpoint is `http://127.0.0.1:10000`. Its literal is blocked before
    // dialing, so no listener is needed.
    assert_blocked(
        config("UseDevelopmentStorage=true;AccountName=devstoreaccount1"),
        context("azure_blob-dev-storage-default"),
        "127.0.0.1",
    )
    .await;
}

#[tokio::test]
async fn blocks_development_storage_proxy() {
    let server = CountingServer::spawn().await;
    let port = server.port();
    // The parser needs an account name to build the development storage endpoint. A proxy
    // URI without a scheme gets the default protocol.
    let cases = [
        (
            format!(
                "UseDevelopmentStorage=true;AccountName=devstoreaccount1;\
                 DevelopmentStorageProxyUri=http://127.0.0.1:{port}"
            ),
            "127.0.0.1",
        ),
        (
            format!(
                "usedevelopmentstorage=TRUE;accountname=devstoreaccount1;\
                 developmentstorageproxyuri=http://127.0.0.1:{port}"
            ),
            "127.0.0.1",
        ),
        (
            format!(
                "UseDevelopmentStorage=true;AccountName=devstoreaccount1;\
                 DevelopmentStorageProxyUri=127.0.0.1:{port}"
            ),
            "127.0.0.1",
        ),
        (
            format!(
                "UseDevelopmentStorage=true;AccountName=devstoreaccount1;\
                 DevelopmentStorageProxyUri=http://localhost:{port}"
            ),
            "localhost",
        ),
    ];

    for (index, (connection_string, host)) in cases.iter().enumerate() {
        assert_blocked(
            config(connection_string),
            context(&format!("azure_blob-dev-storage-proxy-{index}")),
            host,
        )
        .await;
    }
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn shadow_mode_connects_and_reports() {
    vector_lib::metrics::init_test();

    // The literal is reported by the transport and the name by the resolver.
    for host in ["127.0.0.1", "localhost"] {
        let server = CountingServer::spawn().await;
        let before = would_block_total();
        let client = build_client(
            endpoint(host, server.port()),
            "logs".to_owned(),
            GuardMode::Shadow,
            &ProxyConfig::default(),
        )
        .unwrap();
        let sink = config(&endpoint(host, server.port()))
            .build_processor(Some(client), SinkContext::default(), GuardMode::Shadow)
            .unwrap();

        // The server's empty 200 is not a successful upload, so only the connection counts.
        send_event(LogEvent::from("hello"), sink).await;

        assert!(server.accepted() >= 1, "{host}");
        assert!(would_block_total() >= before + 1.0, "{host}");
    }
    assert_eq!(blocked_total(), 0.0);
}

#[tokio::test]
async fn enforce_does_not_follow_redirects() {
    // No redirect is followed, so the target's address does not matter, and a second
    // loopback server stands in for the internal one. Loopback counts as public, so the
    // redirecting endpoint itself is reachable.
    let internal = CountingServer::spawn().await;
    let location = format!("http://{}/", internal.addr());
    let resolver = |mode| GuardedResolver::new(mode).with_predicate(loopback_is_public);

    // Each client gets a fresh server, so `accepted() == 1` shows the 3xx was neither
    // followed nor retried.
    let public = CountingServer::redirecting(&location).await;
    let sink = config(&endpoint("unused.test", 1))
        .build_processor(
            Some(client(
                &endpoint("127.0.0.1", public.port()),
                resolver(GuardMode::Enforce),
            )),
            SinkContext::default(),
            GuardMode::Enforce,
        )
        .unwrap();
    assert_eq!(
        send_event(LogEvent::from("hello"), sink).await,
        BatchStatus::Rejected
    );
    assert_eq!(public.accepted(), 1);

    let public = CountingServer::redirecting(&location).await;
    let healthcheck = build_healthcheck(
        "logs".to_owned(),
        Some(client(
            &endpoint("127.0.0.1", public.port()),
            resolver(GuardMode::Enforce),
        )),
        SinkContext::default(),
    )
    .unwrap();
    timeout(RUN_TIMEOUT, healthcheck)
        .await
        .unwrap()
        .expect_err("the health check gets the redirect");
    assert_eq!(public.accepted(), 1);
    assert_eq!(internal.accepted(), 0);

    let public = CountingServer::redirecting(&location).await;
    build_healthcheck(
        "logs".to_owned(),
        Some(client(
            &endpoint("127.0.0.1", public.port()),
            resolver(GuardMode::Off),
        )),
        SinkContext::default(),
    )
    .unwrap()
    .await
    .unwrap();
    assert!(internal.accepted() >= 1);
}

#[tokio::test]
async fn shadow_follows_and_reports_redirects() {
    vector_lib::metrics::init_test();
    // Loopback counts as public, so only the redirect can be reported.
    let internal = CountingServer::spawn().await;
    let public = CountingServer::redirecting(&format!("http://{}/", internal.addr())).await;
    let resolver = GuardedResolver::new(GuardMode::Shadow).with_predicate(loopback_is_public);

    build_healthcheck(
        "logs".to_owned(),
        Some(client(&endpoint("127.0.0.1", public.port()), resolver)),
        SinkContext::default(),
    )
    .unwrap()
    .await
    .unwrap();

    assert!(internal.accepted() >= 1);
    assert!(would_block_total() >= 1.0);
    assert_eq!(blocked_total(), 0.0);
}

#[tokio::test]
async fn blocks_loopback_proxy() {
    let proxy = CountingServer::spawn().await;
    let cx = SinkContext {
        proxy: proxy_config(&format!("http://{}", proxy.addr())),
        ..context("azure_blob-proxy-literal")
    };

    assert_blocked(
        config("BlobEndpoint=http://public.test/acct"),
        cx,
        "127.0.0.1",
    )
    .await;
    assert_eq!(proxy.accepted(), 0);
}

#[tokio::test]
async fn blocks_proxy_name_resolving_to_loopback() {
    let proxy = CountingServer::spawn().await;
    let cx = SinkContext {
        proxy: proxy_config(&format!("http://localhost:{}", proxy.port())),
        ..context("azure_blob-proxy-name")
    };

    assert_blocked(
        config("BlobEndpoint=http://public.test/acct"),
        cx,
        "localhost",
    )
    .await;
    assert_eq!(proxy.accepted(), 0);
}

#[tokio::test]
async fn blocked_tunnel_proxy_is_not_retried_by_the_sdk() {
    vector_lib::metrics::init_test();
    let proxy = CountingServer::spawn().await;
    // An `https` destination goes through the proxy as a `CONNECT` tunnel.
    let client = build_client(
        "BlobEndpoint=https://public.test/acct".to_owned(),
        "logs".to_owned(),
        GuardMode::Enforce,
        &proxy_config(&format!("http://localhost:{}", proxy.port())),
    )
    .unwrap();

    let error = client
        .get_properties(None)
        .await
        .expect_err("the proxy resolves only to loopback");

    assert_eq!(error.kind(), &ErrorKind::Other);
    // Each SDK retry would count another block.
    assert_eq!(blocked_total(), 1.0);
    assert_eq!(proxy.accepted(), 0);
}

/// `no_proxy` sends the destination around the proxy, and the destination literal is still
/// blocked.
#[tokio::test]
async fn blocks_destination_literal_that_no_proxy_bypasses_the_proxy_for() {
    let proxy = CountingServer::spawn().await;
    let server = CountingServer::spawn().await;
    let cx = SinkContext {
        proxy: serde_json::from_value(serde_json::json!({
            "http": format!("http://localhost:{}", proxy.port()),
            "https": format!("http://localhost:{}", proxy.port()),
            "no_proxy": ["127.0.0.1"],
        }))
        .unwrap(),
        ..context("azure_blob-no-proxy")
    };

    assert_blocked(
        config(&endpoint("127.0.0.1", server.port())),
        cx,
        "127.0.0.1",
    )
    .await;
    assert_eq!(proxy.accepted(), 0);
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn does_not_retry_blocked_batch() {
    vector_lib::metrics::init_test();
    let server = CountingServer::spawn().await;
    let extra = r#"
        request.retry_attempts = 10
        request.retry_initial_backoff_secs = 30
        request.retry_jitter_mode = "None"
        request.retry_max_duration_secs = 60
        "#;

    // A retry would wait the full backoff and outlive the run timeout, and would count a
    // second block. The literal is blocked before sending and the name by the resolver.
    for host in ["127.0.0.1", "localhost"] {
        let before = blocked_total();
        assert_blocked(
            config_with(&endpoint(host, server.port()), extra),
            context(&format!("azure_blob-no-retry-{host}")),
            host,
        )
        .await;
        assert_eq!(blocked_total(), before + 1.0, "{host}");
    }
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn file_consolidation_blocks_restricted_address() {
    // The consolidation task runs on this current-thread runtime, so its counters land in
    // this thread's registry.
    vector_lib::metrics::init_test();
    let server = CountingServer::spawn().await;
    let mut blocked = consolidator(
        &endpoint("127.0.0.1", server.port()),
        GuardMode::Enforce,
        ProxyConfig::default(),
    );

    assert!(blocked.start());
    let reached = wait_until(|| blocked_total() >= 1.0).await;
    blocked.stop();
    assert!(reached, "the consolidation request was not blocked");
    assert_eq!(server.accepted(), 0);

    let mut open = consolidator(
        &endpoint("127.0.0.1", server.port()),
        GuardMode::Off,
        ProxyConfig::default(),
    );
    assert!(open.start());
    let reached = wait_until(|| server.accepted() >= 1).await;
    open.stop();
    assert!(reached, "the unguarded consolidation never connected");
}

#[tokio::test]
async fn file_consolidation_blocks_restricted_proxy() {
    // The consolidation task runs on this current-thread runtime, so its counters land in
    // this thread's registry.
    vector_lib::metrics::init_test();
    let proxy = CountingServer::spawn().await;
    let mut blocked = consolidator(
        "BlobEndpoint=http://public.test/acct",
        GuardMode::Enforce,
        proxy_config(&format!("http://{}", proxy.addr())),
    );

    assert!(blocked.start());
    // Without the proxy the destination name would fail to resolve, and nothing would be
    // blocked.
    let reached = wait_until(|| blocked_total() >= 1.0).await;
    blocked.stop();
    assert!(reached, "the consolidation proxy was not blocked");
    assert_eq!(blocked_total(), 1.0);
    assert_eq!(proxy.accepted(), 0);
}

#[tokio::test]
async fn health_check_and_file_consolidation_block_connection_string_forms() {
    // The consolidation task runs on this current-thread runtime, so its counters land in
    // this thread's registry.
    vector_lib::metrics::init_test();
    let server = CountingServer::spawn().await;
    let port = server.port();
    // The parser needs an account name to build the development storage endpoint.
    // The `localhost` case is blocked by the resolver, the others by the literal check.
    let cases = [
        (
            format!("BlobEndpoint=http://127.0.0.1:{port}/acct"),
            "127.0.0.1",
        ),
        (
            format!("blobendpoint=http://127.0.0.1:{port}/acct"),
            "127.0.0.1",
        ),
        (
            format!("BlobEndpoint=http://localhost:{port}/acct"),
            "localhost",
        ),
        (
            format!(
                "UseDevelopmentStorage=true;AccountName=devstoreaccount1;\
                 DevelopmentStorageProxyUri=http://127.0.0.1:{port}"
            ),
            "127.0.0.1",
        ),
        (
            format!(
                "usedevelopmentstorage=true;accountname=devstoreaccount1;\
                 developmentstorageproxyuri=http://127.0.0.1:{port}"
            ),
            "127.0.0.1",
        ),
    ];

    for (connection_string, host) in &cases {
        let (_sink, healthcheck) = config(connection_string)
            .build(SinkContext::default())
            .await
            .unwrap();
        expect_health_check_blocked(healthcheck, host).await;

        assert_consolidation_blocked(connection_string).await;
    }
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn allow_internal_destinations_reaches_loopback() {
    let server = CountingServer::spawn().await;
    let config = config_with(
        &endpoint("127.0.0.1", server.port()),
        "allow_internal_destinations = true",
    );
    let (sink, healthcheck) = config.build(SinkContext::default()).await.unwrap();

    healthcheck.await.unwrap();
    assert!(server.accepted() >= 1);

    // The server's empty 200 is not a successful upload, so only the connection counts.
    let before = server.accepted();
    send_event(LogEvent::from("hello"), sink).await;
    assert!(server.accepted() > before);
}
