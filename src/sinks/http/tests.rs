//! Unit tests for the `http` sink.

use std::{
    future::ready,
    sync::{Arc, atomic},
};

use bytes::{Buf, Bytes};
use flate2::read::{MultiGzDecoder, ZlibDecoder};
use futures::stream;
use headers::{Authorization, HeaderMapExt};
use hyper::{Body, Method, Response, StatusCode};
use serde::{Deserialize, de};
use vector_lib::{
    codecs::{
        JsonSerializerConfig, NewlineDelimitedEncoderConfig, TextSerializerConfig,
        encoding::{Framer, FramingConfig},
    },
    event::{BatchNotifier, BatchStatus, Event, LogEvent},
    finalization::AddBatchNotifier,
};

use super::{
    config::{HttpSinkConfig, validate_headers, validate_payload_wrapper},
    encoder::HttpEncoder,
};
use crate::{
    assert_downcast_matches,
    codecs::{EncodingConfigWithFraming, SinkType},
    log_event,
    sinks::{
        prelude::*,
        util::{
            encoding::Encoder as _,
            http::HeaderValidationError,
            test::{
                build_test_server, build_test_server_generic, build_test_server_status,
                get_received_gzip,
            },
        },
    },
    test_util::{
        addr::next_addr,
        components::{
            self, COMPONENT_ERROR_TAGS, HTTP_SINK_TAGS, init_test, run_and_assert_sink_compliance,
            run_and_assert_sink_error_with_events,
        },
        create_events_batch_with_fn, random_lines_with_stream,
    },
};

#[test]
fn generate_config() {
    crate::test_util::test_generate_config::<HttpSinkConfig>();
}

fn default_cfg(encoding: EncodingConfigWithFraming) -> HttpSinkConfig {
    HttpSinkConfig {
        uri: Default::default(),
        method: Default::default(),
        auth: Default::default(),
        headers: Default::default(),
        compression: Default::default(),
        encoding,
        payload_prefix: Default::default(),
        payload_suffix: Default::default(),
        batch: Default::default(),
        request: Default::default(),
        tls: Default::default(),
        acknowledgements: Default::default(),
        allow_internal_destinations: Default::default(),
    }
}

#[test]
fn http_encode_event_text() {
    let event = Event::Log(LogEvent::from("hello world"));

    let cfg = default_cfg((None::<FramingConfig>, TextSerializerConfig::default()).into());
    let encoder = cfg.build_encoder().unwrap();
    let transformer = cfg.encoding.transformer();

    let encoder = HttpEncoder::new(encoder, transformer, "".to_owned(), "".to_owned());

    let mut encoded = vec![];
    let (encoded_size, _byte_size) = encoder.encode_input(vec![event], &mut encoded).unwrap();

    assert_eq!(encoded, Vec::from("hello world\n"));
    assert_eq!(encoded.len(), encoded_size);
}

#[test]
fn http_encode_event_ndjson() {
    let event = Event::Log(LogEvent::from("hello world"));

    let cfg = default_cfg(
        (
            Some(NewlineDelimitedEncoderConfig::new()),
            JsonSerializerConfig::default(),
        )
            .into(),
    );
    let encoder = cfg.build_encoder().unwrap();
    let transformer = cfg.encoding.transformer();

    let encoder = HttpEncoder::new(encoder, transformer, "".to_owned(), "".to_owned());

    let mut encoded = vec![];
    encoder.encode_input(vec![event], &mut encoded).unwrap();

    #[derive(Deserialize, Debug)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)] // deserialize all fields
    struct ExpectedEvent {
        message: String,
        timestamp: chrono::DateTime<chrono::Utc>,
    }

    let output = serde_json::from_slice::<ExpectedEvent>(&encoded[..]).unwrap();

    assert_eq!(output.message, "hello world".to_string());
}

#[test]
fn http_validates_normal_headers() {
    let config = r#"
        uri = "http://$IN_ADDR/frames"
        encoding.codec = "text"
        [request.headers]
        Auth = "token:thing_and-stuff"
        X-Custom-Nonsense = "_%_{}_-_&_._`_|_~_!_#_&_$_"
        "#;
    let config: HttpSinkConfig = toml::from_str(config).unwrap();

    assert!(validate_headers(&config.request.headers, false).is_ok());
}

#[test]
fn http_catches_bad_header_names() {
    let config = r#"
        uri = "http://$IN_ADDR/frames"
        encoding.codec = "text"
        [request.headers]
        "\u0001" = "bad"
        "#;
    let config: HttpSinkConfig = toml::from_str(config).unwrap();

    assert_downcast_matches!(
        validate_headers(&config.request.headers, false).unwrap_err(),
        HeaderValidationError,
        HeaderValidationError::InvalidHeaderName { .. }
    );
}

#[test]
fn http_validates_payload_prefix_and_suffix() {
    let config = r#"
        uri = "http://$IN_ADDR/"
        encoding.codec = "json"
        payload_prefix = '{"data":'
        payload_suffix = "}"
        "#;
    let config: HttpSinkConfig = toml::from_str(config).unwrap();
    let (framer, serializer) = config.encoding.build(SinkType::MessageBased).unwrap();
    let encoder = Encoder::<Framer>::new(framer, serializer);
    assert!(
        validate_payload_wrapper(&config.payload_prefix, &config.payload_suffix, &encoder).is_ok()
    );
}

#[test]
fn http_validates_payload_prefix_and_suffix_fails_on_invalid_json() {
    let config = r#"
        uri = "http://$IN_ADDR/"
        encoding.codec = "json"
        payload_prefix = '{"data":'
        payload_suffix = ""
        "#;
    let config: HttpSinkConfig = toml::from_str(config).unwrap();
    let (framer, serializer) = config.encoding.build(SinkType::MessageBased).unwrap();
    let encoder = Encoder::<Framer>::new(framer, serializer);
    assert!(
        validate_payload_wrapper(&config.payload_prefix, &config.payload_suffix, &encoder).is_err()
    );
}

// TODO: Fix failure on GH Actions using macos-latest image.
#[cfg(not(target_os = "macos"))]
#[tokio::test]
#[should_panic(expected = "Authorization header can not be used with defined auth options")]
async fn http_headers_auth_conflict() {
    let config = r#"
        uri = "http://$IN_ADDR/"
        encoding.codec = "text"
        [request.headers]
        Authorization = "Basic base64encodedstring"
        [auth]
        strategy = "basic"
        user = "user"
        password = "password"
        "#;
    let config: HttpSinkConfig = toml::from_str(config).unwrap();

    let cx = SinkContext::default();

    _ = config.build(cx).await.unwrap();
}

#[tokio::test]
async fn http_happy_path_post() {
    run_sink(
        r#"
        [auth]
        strategy = "basic"
        user = "waldo"
        password = "hunter2"
    "#,
        |parts| {
            assert_eq!(Method::POST, parts.method);
            assert_eq!("/frames", parts.uri.path());
            assert_eq!(
                Some(Authorization::basic("waldo", "hunter2")),
                parts.headers.typed_get()
            );
        },
    )
    .await;
}

#[tokio::test]
async fn http_happy_path_put() {
    run_sink(
        r#"
        method = "put"
        [auth]
        strategy = "basic"
        user = "waldo"
        password = "hunter2"
    "#,
        |parts| {
            assert_eq!(Method::PUT, parts.method);
            assert_eq!("/frames", parts.uri.path());
            assert_eq!(
                Some(Authorization::basic("waldo", "hunter2")),
                parts.headers.typed_get()
            );
        },
    )
    .await;
}

#[tokio::test]
async fn http_passes_custom_headers() {
    run_sink(
        r#"
        [request.headers]
        foo = "bar"
        baz = "quux"
    "#,
        |parts| {
            assert_eq!(Method::POST, parts.method);
            assert_eq!("/frames", parts.uri.path());
            assert_eq!(
                Some("bar"),
                parts.headers.get("foo").map(|v| v.to_str().unwrap())
            );
            assert_eq!(
                Some("quux"),
                parts.headers.get("baz").map(|v| v.to_str().unwrap())
            );
        },
    )
    .await;
}

#[tokio::test]
async fn http_passes_template_headers() {
    run_sink_with_events(
        r#"
        [request.headers]
        Static-Header = "static-value"
        Accept = "application/vnd.api+json"
        X-Event-Level = "{{level}}"
        X-Event-Message = "{{message}}"
        X-Static-Template = "constant-value"
    "#,
        || {
            let mut event = Event::Log(LogEvent::from("test message"));
            event.as_mut_log().insert("level", "info");
            event.as_mut_log().insert("message", "templated message");
            event
        },
        10,
        |parts| {
            assert_eq!(
                Some("static-value"),
                parts
                    .headers
                    .get("Static-Header")
                    .map(|v| v.to_str().unwrap())
            );

            assert_eq!(
                Some("application/vnd.api+json"),
                parts.headers.get("Accept").map(|v| v.to_str().unwrap())
            );

            assert_eq!(
                Some("constant-value"),
                parts
                    .headers
                    .get("X-Static-Template")
                    .map(|v| v.to_str().unwrap())
            );

            assert_eq!(
                Some("info"),
                parts
                    .headers
                    .get("X-Event-Level")
                    .map(|v| v.to_str().unwrap())
            );
            assert_eq!(
                Some("templated message"),
                parts
                    .headers
                    .get("X-Event-Message")
                    .map(|v| v.to_str().unwrap())
            );
        },
    )
    .await;
}

#[tokio::test]
async fn http_template_headers_missing_fields() {
    run_sink_with_events(
        r#"
        [request.headers]
        X-Required-Field = "{{required_field}}"
        X-Static = "static-value"
    "#,
        || {
            let mut event = Event::Log(LogEvent::from("good event"));
            event.as_mut_log().insert("required_field", "present");
            event
        },
        10,
        |parts| {
            assert_eq!(
                Some("present"),
                parts
                    .headers
                    .get("X-Required-Field")
                    .map(|v| v.to_str().unwrap())
            );
            assert_eq!(
                Some("static-value"),
                parts.headers.get("X-Static").map(|v| v.to_str().unwrap())
            );
        },
    )
    .await;
}

#[tokio::test]
async fn retries_on_no_connection() {
    components::assert_sink_compliance(&HTTP_SINK_TAGS, async {
        let num_lines = 10;

        let (in_addr, sink) = build_sink("").await;

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (input_lines, events) = random_lines_with_stream(100, num_lines, Some(batch));
        let pump = tokio::spawn(sink.run(events));

        // This ordering starts the sender before the server has built
        // its accepting socket. The delay below ensures that the sink
        // attempts to connect at least once before creating the
        // listening socket.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let (rx, trigger, server) = build_test_server(in_addr);
        tokio::spawn(server);

        pump.await.unwrap().unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let output_lines = get_received_gzip(rx, |parts| {
            assert_eq!(Method::POST, parts.method);
            assert_eq!("/frames", parts.uri.path());
        })
        .await;

        assert_eq!(num_lines, output_lines.len());
        assert_eq!(input_lines, output_lines);
    })
    .await;
}

#[tokio::test]
async fn retries_on_temporary_error() {
    components::assert_sink_compliance(&HTTP_SINK_TAGS, async {
        const NUM_LINES: usize = 1000;
        const NUM_FAILURES: usize = 2;

        let (in_addr, sink) = build_sink("").await;

        let counter = Arc::new(atomic::AtomicUsize::new(0));
        let in_counter = Arc::clone(&counter);
        let (rx, trigger, server) = build_test_server_generic(in_addr, move || {
            let count = in_counter.fetch_add(1, atomic::Ordering::Relaxed);
            if count < NUM_FAILURES {
                // Send a temporary error for the first two responses
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::empty())
                    .unwrap_or_else(|_| unreachable!())
            } else {
                Response::new(Body::empty())
            }
        });

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (input_lines, events) = random_lines_with_stream(100, NUM_LINES, Some(batch));
        let pump = sink.run(events);

        tokio::spawn(server);

        pump.await.unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let output_lines = get_received_gzip(rx, |parts| {
            assert_eq!(Method::POST, parts.method);
            assert_eq!("/frames", parts.uri.path());
        })
        .await;

        let tries = counter.load(atomic::Ordering::Relaxed);
        assert!(tries > NUM_FAILURES);
        assert_eq!(NUM_LINES, output_lines.len());
        assert_eq!(input_lines, output_lines);
    })
    .await;
}

#[tokio::test]
async fn fails_on_permanent_error() {
    components::assert_sink_error(&COMPONENT_ERROR_TAGS, async {
        let num_lines = 1000;

        let (in_addr, sink) = build_sink("").await;

        let (rx, trigger, server) = build_test_server_status(in_addr, StatusCode::FORBIDDEN);

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (_input_lines, events) = random_lines_with_stream(100, num_lines, Some(batch));
        let pump = sink.run(events);

        tokio::spawn(server);

        pump.await.unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));

        let output_lines =
            get_received_gzip(rx, |_| unreachable!("There should be no lines")).await;
        assert!(output_lines.is_empty());
    })
    .await;
}

#[tokio::test]
async fn json_gzip_compression() {
    json_compression("gzip").await;
}

#[tokio::test]
async fn json_zstd_compression() {
    json_compression("zstd").await;
}

#[tokio::test]
async fn json_zlib_compression() {
    json_compression("zlib").await;
}

#[tokio::test]
async fn json_gzip_compression_with_payload_wrapper() {
    json_compression_with_payload_wrapper("gzip").await;
}

#[tokio::test]
async fn json_zlib_compression_with_payload_wrapper() {
    json_compression_with_payload_wrapper("zlib").await;
}

#[tokio::test]
async fn json_zstd_compression_with_payload_wrapper() {
    json_compression_with_payload_wrapper("zstd").await;
}

async fn json_compression(compression: &str) {
    components::assert_sink_compliance(&HTTP_SINK_TAGS, async {
        let num_lines = 1000;

        let (_guard, in_addr) = next_addr();

        let config = r#"
        uri = "http://$IN_ADDR/frames"
        allow_internal_destinations = true
        compression = "$COMPRESSION"
        encoding.codec = "json"
        method = "post"

        [auth]
        strategy = "basic"
        user = "waldo"
        password = "hunter2"
    "#
        .replace("$IN_ADDR", &in_addr.to_string())
        .replace("$COMPRESSION", compression);

        let config: HttpSinkConfig = toml::from_str(&config).unwrap();

        let cx = SinkContext::default();

        let (sink, _) = config.build(cx).await.unwrap();
        let (rx, trigger, server) = build_test_server(in_addr);

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (input_lines, events) = random_lines_with_stream(100, num_lines, Some(batch));
        let pump = sink.run(events);

        tokio::spawn(server);

        pump.await.unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let output_lines = rx
            .flat_map(|(parts, body)| {
                assert_eq!(Method::POST, parts.method);
                assert_eq!("/frames", parts.uri.path());
                assert_eq!(
                    Some(Authorization::basic("waldo", "hunter2")),
                    parts.headers.typed_get()
                );
                let lines: Vec<serde_json::Value> = parse_compressed_json(compression, body);
                stream::iter(lines)
            })
            .map(|line| line.get("message").unwrap().as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
            .await;

        assert_eq!(num_lines, output_lines.len());
        assert_eq!(input_lines, output_lines);
    })
    .await;
}

async fn json_compression_with_payload_wrapper(compression: &str) {
    components::assert_sink_compliance(&HTTP_SINK_TAGS, async {
        let num_lines = 1000;

        let (_guard, in_addr) = next_addr();

        let config = r#"
        uri = "http://$IN_ADDR/frames"
        allow_internal_destinations = true
        compression = "$COMPRESSION"
        encoding.codec = "json"
        payload_prefix = '{"data":'
        payload_suffix = "}"
        method = "post"

        [auth]
        strategy = "basic"
        user = "waldo"
        password = "hunter2"
    "#
        .replace("$IN_ADDR", &in_addr.to_string())
        .replace("$COMPRESSION", compression);

        let config: HttpSinkConfig = toml::from_str(&config).unwrap();

        let cx = SinkContext::default();

        let (sink, _) = config.build(cx).await.unwrap();
        let (rx, trigger, server) = build_test_server(in_addr);

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (input_lines, events) = random_lines_with_stream(100, num_lines, Some(batch));
        let pump = sink.run(events);

        tokio::spawn(server);

        pump.await.unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let output_lines = rx
            .flat_map(|(parts, body)| {
                assert_eq!(Method::POST, parts.method);
                assert_eq!("/frames", parts.uri.path());
                assert_eq!(
                    Some(Authorization::basic("waldo", "hunter2")),
                    parts.headers.typed_get()
                );

                let message: serde_json::Value = parse_compressed_json(compression, body);

                let lines: Vec<serde_json::Value> = message["data"].as_array().unwrap().to_vec();
                stream::iter(lines)
            })
            .map(|line| line.get("message").unwrap().as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
            .await;

        assert_eq!(num_lines, output_lines.len());
        assert_eq!(input_lines, output_lines);
    })
    .await;
}

#[tokio::test]
async fn templateable_uri_path() {
    init_test();
    fn create_event_with_id(id: i64) -> Event {
        log_event!["id" => id]
    }

    let num_events_per_id = 100;
    let an_id = 1;
    let another_id = 2;
    let (_guard, in_addr) = next_addr();

    let config = format!(
        r#"
        uri = "http://{in_addr}/id/{{{{id}}}}"
        allow_internal_destinations = true
        encoding.codec = "json"
        "#
    );

    let config: HttpSinkConfig = toml::from_str(&config).unwrap();

    let cx = SinkContext::default();

    let (sink, _) = config.build(cx).await.unwrap();
    let (rx, trigger, server) = build_test_server(in_addr);

    let (some_events_with_an_id, mut a_receiver) =
        create_events_batch_with_fn(|| create_event_with_id(an_id), num_events_per_id);
    let (some_events_with_another_id, mut another_receiver) =
        create_events_batch_with_fn(|| create_event_with_id(another_id), num_events_per_id);
    let all_events = some_events_with_an_id
        .into_iter()
        .chain(some_events_with_another_id);
    let event_stream = stream::iter(all_events);

    tokio::spawn(server);

    run_and_assert_sink_compliance(sink, event_stream, &HTTP_SINK_TAGS).await;

    drop(trigger);

    assert_eq!(a_receiver.try_recv(), Ok(BatchStatus::Delivered));
    assert_eq!(another_receiver.try_recv(), Ok(BatchStatus::Delivered));

    let request_batches = rx
        .inspect(|(parts, body)| {
            let events: Vec<serde_json::Value> = serde_json::from_slice(body).unwrap();

            // Assert that all the events are received
            assert_eq!(events.len(), num_events_per_id);

            // Assert that all events have the same id
            let expected_event_id = events[0]["id"].as_i64().unwrap();

            for event in events {
                let event_id = event["id"].as_i64().unwrap();
                assert_eq!(event_id, expected_event_id)
            }

            // Assert that the uri path is the expected one for the given id
            let expected_uri_path = format!("/id/{expected_event_id}");
            assert_eq!(parts.uri.path(), expected_uri_path);
        })
        .collect::<Vec<_>>()
        .await;
    assert_eq!(request_batches.len(), 2)
}

#[tokio::test]
async fn templateable_uri_auth() {
    init_test();

    fn create_event_with_user_and_pass(user: &str, pass: &str) -> Event {
        log_event!["user" => user, "pass" => pass]
    }

    let num_events_per_auth = 100;
    let an_user = "an_user";
    let a_pass = "a_pass";
    let another_user = "another_user";
    let another_pass = "another_pass";
    let (_guard, in_addr) = next_addr();
    let config = format!(
        r#"
        uri = "http://{{{{user}}}}:{{{{pass}}}}@{in_addr}/"
        allow_internal_destinations = true
        encoding.codec = "json"
        "#
    );

    let config: HttpSinkConfig = toml::from_str(&config).unwrap();

    let cx = SinkContext::default();

    let (sink, _) = config.build(cx).await.unwrap();
    let (rx, trigger, server) = build_test_server(in_addr);

    let (some_events_with_an_auth, mut a_receiver) = create_events_batch_with_fn(
        || create_event_with_user_and_pass(an_user, a_pass),
        num_events_per_auth,
    );
    let (some_events_with_another_auth, mut another_receiver) = create_events_batch_with_fn(
        || create_event_with_user_and_pass(another_user, another_pass),
        num_events_per_auth,
    );
    let all_events = some_events_with_an_auth
        .into_iter()
        .chain(some_events_with_another_auth);
    let event_stream = stream::iter(all_events);

    tokio::spawn(server);

    run_and_assert_sink_compliance(sink, event_stream, &HTTP_SINK_TAGS).await;

    drop(trigger);

    assert_eq!(a_receiver.try_recv(), Ok(BatchStatus::Delivered));
    assert_eq!(another_receiver.try_recv(), Ok(BatchStatus::Delivered));

    let request_batches = rx
        .inspect(|(parts, body)| {
            let events: Vec<serde_json::Value> = serde_json::from_slice(body).unwrap();

            // Assert that all the events are received
            assert_eq!(events.len(), num_events_per_auth);

            // Assert that all events have the same user & pass
            let expected_user = events[0]["user"].as_str().unwrap().to_string();
            let expected_pass = events[0]["pass"].as_str().unwrap().to_string();

            for event in events {
                let event_user = event["user"].as_str().unwrap();
                let event_pass = event["pass"].as_str().unwrap();
                assert_eq!(event_user, expected_user);
                assert_eq!(event_pass, expected_pass);
            }

            // Assert that the auth is the expected one for the given user & pass
            let expected_auth = Authorization::basic(&expected_user, &expected_pass);
            assert_eq!(parts.headers.typed_get(), Some(expected_auth));
        })
        .collect::<Vec<_>>()
        .await;
    assert_eq!(request_batches.len(), 2);
}

#[tokio::test]
async fn missing_field_in_uri_template() {
    init_test();

    let (_guard, in_addr) = next_addr();
    let config = format!(
        r#"
        uri = "http://{in_addr}/{{{{missing_field}}}}"
        allow_internal_destinations = true
        encoding.codec = "json"
        "#
    );
    let config: HttpSinkConfig = toml::from_str(&config).unwrap();

    let cx = SinkContext::default();

    let (sink, _) = config.build(cx).await.unwrap();
    let (rx, trigger, server) = build_test_server(in_addr);

    let (batch, mut receiver) = BatchNotifier::new_with_receiver();
    let mut event = Event::Log(LogEvent::default());
    event.add_batch_notifier(batch);

    tokio::spawn(server);
    let expected_emitted_error_events = ["TemplateRenderingError"];
    run_and_assert_sink_error_with_events(
        sink,
        stream::once(ready(event)),
        &expected_emitted_error_events,
        &COMPONENT_ERROR_TAGS,
    )
    .await;

    drop(trigger);

    // TODO(https://github.com/vectordotdev/vector/issues/23366): Currently, When the KeyPartitioner fails to build the batch key from
    // an event, the finalizer is not notified with
    // EventStatus::Rejected. The error is silently ignored.
    // See src/sinks/http/sink.rs:47
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    // No requests should have been made to the server
    let requests = rx.collect::<Vec<_>>().await;
    assert!(requests.is_empty());
}

#[tokio::test]
async fn http_uri_auth_conflict() {
    init_test();

    let (_guard, in_addr) = next_addr();
    let config = format!(
        r#"
        uri = "http://user:pass@{in_addr}/"
        allow_internal_destinations = true
        encoding.codec = "json"
        auth.strategy = "basic"
        auth.user = "user"
        auth.password = "pass"
        "#
    );
    let config: HttpSinkConfig = toml::from_str(&config).unwrap();

    let cx = SinkContext::default();

    let (sink, _) = config.build(cx).await.unwrap();
    let (rx, trigger, server) = build_test_server(in_addr);

    let (batch, mut receiver) = BatchNotifier::new_with_receiver();
    let mut event = Event::Log(LogEvent::default());
    event.add_batch_notifier(batch);

    tokio::spawn(server);

    let expected_emitted_error_events = ["CallError", "SinkRequestBuildError"];
    run_and_assert_sink_error_with_events(
        sink,
        stream::once(ready(event)),
        &expected_emitted_error_events,
        &COMPONENT_ERROR_TAGS,
    )
    .await;

    drop(trigger);

    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));

    // No requests should have been made to the server
    let requests = rx.collect::<Vec<_>>().await;
    assert!(requests.is_empty());
}

fn parse_compressed_json<T>(compression: &str, buf: Bytes) -> T
where
    T: de::DeserializeOwned,
{
    match compression {
        "gzip" => serde_json::from_reader(MultiGzDecoder::new(buf.reader())).unwrap(),
        "zstd" => serde_json::from_reader(zstd::Decoder::new(buf.reader()).unwrap()).unwrap(),
        "zlib" => serde_json::from_reader(ZlibDecoder::new(buf.reader())).unwrap(),
        _ => panic!("undefined compression: {compression}"),
    }
}

async fn run_sink(extra_config: &str, assert_parts: impl Fn(http::request::Parts)) {
    let num_lines = 1000;

    let (in_addr, sink) = build_sink(extra_config).await;

    let (rx, trigger, server) = build_test_server(in_addr);
    tokio::spawn(server);

    let (batch, mut receiver) = BatchNotifier::new_with_receiver();
    let (input_lines, events) = random_lines_with_stream(100, num_lines, Some(batch));
    components::run_and_assert_sink_compliance(sink, events, &HTTP_SINK_TAGS).await;
    drop(trigger);

    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    let output_lines = get_received_gzip(rx, assert_parts).await;

    assert_eq!(num_lines, output_lines.len());
    assert_eq!(input_lines, output_lines);
}

async fn run_sink_with_events(
    extra_config: &str,
    event_generator: impl Fn() -> Event + Clone,
    num_events: usize,
    assert_parts: impl Fn(http::request::Parts),
) {
    let (in_addr, sink) = build_sink(extra_config).await;
    let (rx, trigger, server) = build_test_server(in_addr);
    tokio::spawn(server);

    let (events, mut receiver) = create_events_batch_with_fn(event_generator, num_events);
    let events = stream::iter(events);

    components::run_and_assert_sink_compliance(sink, events, &HTTP_SINK_TAGS).await;
    drop(trigger);

    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));
    let _output_lines = get_received_gzip(rx, assert_parts).await;
}

async fn build_sink(extra_config: &str) -> (std::net::SocketAddr, crate::sinks::VectorSink) {
    let (_guard, in_addr) = next_addr();

    let config = format!(
        r#"
                uri = "http://{in_addr}/frames"
                allow_internal_destinations = true
                compression = "gzip"
                framing.method = "newline_delimited"
                encoding.codec = "json"
                {extra_config}
            "#,
    );
    let config: HttpSinkConfig = toml::from_str(&config).unwrap();

    let cx = SinkContext::default();

    let (sink, _) = config.build(cx).await.unwrap();
    (in_addr, sink)
}

/// The SSRF guard as the sink applies it. Tests run without the deployment switch, so a
/// sink that does not opt out is guarded in `Enforce` mode.
mod ssrf {
    use std::{str::FromStr, sync::atomic::Ordering};

    use futures::{Stream, StreamExt, channel::mpsc};
    use mezmo::MezmoContext;
    use tokio::time::timeout;
    use vector_lib::event::{BatchNotifier, BatchStatus, Event, EventArray, LogEvent};

    use crate::{
        config::{ProxyConfig, SinkConfig, SinkContext},
        http::HttpClient,
        mezmo::user_trace::UserLogSubscription,
        sinks::{http::config::HttpSinkConfig, util::UriSerde},
        ssrf::{GuardMode, GuardedResolver},
        test_util::ssrf::{
            CountingServer, RUN_TIMEOUT, blocked_total, loopback_is_public, send_event,
            spawn_connect_proxy, spawn_tls_server, would_block_total,
        },
        tls::{MaybeTlsSettings, TEST_PEM_CA_PATH, TlsConfig},
    };

    const BLOCKED: &str = "Blocked request to restricted address";

    fn config(uri: &str) -> HttpSinkConfig {
        config_with("", uri)
    }

    fn config_with(extra: &str, uri: &str) -> HttpSinkConfig {
        toml::from_str(&format!(
            r#"
            uri = "{uri}"
            encoding.codec = "json"
            {extra}
            "#
        ))
        .unwrap()
    }

    /// A sink context whose user logs are tagged with `component`.
    fn context(component: &str) -> SinkContext {
        let id = format!("v1:http:sink:{component}:pipeline_1:account_1");
        SinkContext {
            mezmo_ctx: Some(MezmoContext::try_from(id).unwrap()),
            ..SinkContext::default()
        }
    }

    fn proxy_config(proxy: &str) -> ProxyConfig {
        ProxyConfig {
            http: Some(proxy.to_owned()),
            https: Some(proxy.to_owned()),
            ..ProxyConfig::default()
        }
    }

    /// A guarded client that treats loopback as public, so a loopback server stands in
    /// for a public endpoint. CI cannot dial a real public address.
    fn public_loopback_client(proxy: &ProxyConfig, tls: impl Into<MaybeTlsSettings>) -> HttpClient {
        let resolver = GuardedResolver::new(GuardMode::Enforce).with_predicate(loopback_is_public);
        HttpClient::new_with_resolver(tls, proxy, resolver).unwrap()
    }

    /// Asserts that one event sent through a sink built from `config` is rejected as
    /// blocked, and that the user log names `host`.
    async fn assert_blocked(config: HttpSinkConfig, cx: SinkContext, host: &str) {
        assert_event_blocked(config, cx, LogEvent::from("hello"), host).await;
    }

    async fn assert_event_blocked(
        config: HttpSinkConfig,
        cx: SinkContext,
        event: LogEvent,
        host: &str,
    ) {
        let component = cx.mezmo_ctx.as_ref().unwrap().component_id().to_owned();
        let logs = UserLogSubscription::subscribe().into_stream();
        let (sink, _) = config.build(cx).await.unwrap();

        assert_eq!(
            send_event(event, sink).await,
            BatchStatus::Rejected,
            "{host}"
        );
        expect_user_log(&component, &format!("{BLOCKED}: {host}"), logs).await;
    }

    /// Waits for a user log from `component` whose message contains `expected`.
    async fn expect_user_log(
        component: &str,
        expected: &str,
        mut logs: impl Stream<Item = LogEvent> + Unpin,
    ) {
        let found = timeout(RUN_TIMEOUT, async {
            while let Some(log) = logs.next().await {
                let from_component = log
                    .get("meta.mezmo.component_id")
                    .and_then(|id| id.as_str())
                    .is_some_and(|id| id == component);
                let matches = log
                    .get_message()
                    .and_then(|message| message.as_str())
                    .is_some_and(|message| message.contains(expected));
                if from_component && matches {
                    return true;
                }
            }
            false
        })
        .await;
        assert!(
            matches!(found, Ok(true)),
            "no user log from {component} containing {expected:?}"
        );
    }

    #[test]
    fn allow_internal_destinations_defaults_to_false() {
        let config = config("http://example.com/");
        assert!(!config.allow_internal_destinations);
    }

    #[tokio::test]
    async fn blocks_loopback_ip_literal() {
        let server = CountingServer::spawn().await;
        let uri = format!("http://127.0.0.1:{}/", server.port());

        assert_blocked(config(&uri), context("loopback-literal"), "127.0.0.1").await;
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn blocks_name_resolving_to_loopback() {
        let server = CountingServer::spawn().await;
        let uri = format!("http://localhost:{}/", server.port());

        assert_blocked(config(&uri), context("loopback-name"), "localhost").await;
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn blocks_ipv6_loopback() {
        // Some CI hosts have no IPv6 loopback; there is nothing to test there.
        let Ok(server) = CountingServer::bind("[::1]:0").await else {
            return;
        };
        let uri = format!("http://[::1]:{}/", server.port());

        assert_blocked(config(&uri), context("loopback-v6"), "[::1]").await;
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn blocks_alternate_ipv4_loopback_spellings() {
        // Neither parses as an IP literal, so both reach the resolver, which reads them
        // as 127.0.0.1.
        let server = CountingServer::spawn().await;

        for host in ["2130706433", "127.1"] {
            let uri = format!("http://{host}:{}/", server.port());
            let cx = context(&format!("alternate-{host}"));
            assert_blocked(config(&uri), cx, host).await;
        }
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn blocks_mapped_and_unspecified_addresses() {
        let server = CountingServer::spawn().await;

        for (index, host) in ["[::ffff:127.0.0.1]", "[::ffff:169.254.169.254]", "0.0.0.0"]
            .into_iter()
            .enumerate()
        {
            let uri = format!("http://{host}:{}/", server.port());
            assert_blocked(config(&uri), context(&format!("special-{index}")), host).await;
        }
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn blocks_templated_uri_rendering_to_restricted_host() {
        let server = CountingServer::spawn().await;
        let uri = format!("http://{{{{ dest }}}}:{}/", server.port());
        let mut event = LogEvent::from("hello");
        event.insert("dest", "127.0.0.1");

        assert_event_blocked(config(&uri), context("templated"), event, "127.0.0.1").await;
        assert_eq!(server.accepted(), 0);
    }

    /// Asserts that the health check of a sink with `uri` as both its destination and its
    /// health check URI fails as blocked, naming `host`.
    async fn assert_health_check_blocked(uri: &str, mut cx: SinkContext, host: &str) {
        cx.healthcheck.uri = Some(UriSerde::from_str(uri).unwrap());

        let (_sink, healthcheck) = config(uri).build(cx).await.unwrap();
        let error = timeout(RUN_TIMEOUT, healthcheck)
            .await
            .unwrap()
            .expect_err("the health check must be blocked");

        assert_eq!(error.to_string(), format!("{BLOCKED}: {host}"));
    }

    #[tokio::test]
    async fn health_check_blocks_restricted_uri() {
        let server = CountingServer::spawn().await;
        let uri = format!("http://127.0.0.1:{}/", server.port());

        assert_health_check_blocked(&uri, SinkContext::default(), "127.0.0.1").await;
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn health_check_blocks_name_resolving_to_loopback() {
        let server = CountingServer::spawn().await;
        let uri = format!("http://localhost:{}/", server.port());

        assert_health_check_blocked(&uri, SinkContext::default(), "localhost").await;
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn health_check_blocks_loopback_proxy() {
        let proxy = CountingServer::spawn().await;
        let cx = SinkContext {
            proxy: proxy_config(&format!("http://{}", proxy.addr())),
            ..SinkContext::default()
        };

        assert_health_check_blocked("http://example.com/", cx, "127.0.0.1").await;
        assert_eq!(proxy.accepted(), 0);
    }

    #[tokio::test]
    async fn does_not_retry_blocked_batch() {
        // A name, so the block comes from the resolver rather than the literal pre-check.
        let server = CountingServer::spawn().await;
        let uri = format!("http://localhost:{}/", server.port());
        let config = config_with(
            r#"
            request.retry_attempts = 10
            request.retry_initial_backoff_secs = 60
            request.retry_max_duration_secs = 60
            "#,
            &uri,
        );

        assert_blocked(config, context("no-retry"), "localhost").await;
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn keeps_processing_after_blocked_batches() {
        let server = CountingServer::spawn().await;
        let config = config_with("batch.max_events = 1", "http://{{ dest }}/");
        let client = public_loopback_client(&ProxyConfig::default(), None);
        let (sink, _) = config
            .build_with_client(client, SinkContext::default())
            .await
            .unwrap();

        let (tx, rx) = mpsc::unbounded();
        let run = tokio::spawn(sink.run(rx.map(EventArray::from)));
        let send = |dest: String| {
            let (batch, receiver) = BatchNotifier::new_with_receiver();
            let mut event = LogEvent::from("hello").with_batch_notifier(&batch);
            event.insert("dest", dest);
            tx.unbounded_send(Event::Log(event)).unwrap();
            timeout(RUN_TIMEOUT, receiver)
        };

        for dest in ["10.1.2.3:80", "169.254.169.254:80", "[fd00::1]:80"] {
            let status = send(dest.to_owned()).await.unwrap();
            assert_eq!(status, BatchStatus::Rejected, "{dest}");
        }
        let status = send(server.addr().to_string()).await.unwrap();
        assert_eq!(status, BatchStatus::Delivered);
        assert_eq!(server.accepted(), 1);

        drop(tx);
        timeout(RUN_TIMEOUT, run).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn blocks_loopback_proxy() {
        let proxy = CountingServer::spawn().await;

        // Both a plain HTTP request and an HTTPS `CONNECT` tunnel dial the proxy.
        for (index, uri) in ["http://example.com/", "https://example.com/"]
            .into_iter()
            .enumerate()
        {
            let cx = SinkContext {
                proxy: proxy_config(&format!("http://{}", proxy.addr())),
                ..context(&format!("proxy-literal-{index}"))
            };
            assert_blocked(config(uri), cx, "127.0.0.1").await;
        }
        assert_eq!(proxy.accepted(), 0);
    }

    #[tokio::test]
    async fn blocks_proxy_name_resolving_to_loopback() {
        let proxy = CountingServer::spawn().await;
        let cx = SinkContext {
            proxy: proxy_config(&format!("http://localhost:{}", proxy.port())),
            ..context("proxy-name")
        };

        assert_blocked(config("http://example.com/"), cx, "localhost").await;
        assert_eq!(proxy.accepted(), 0);
    }

    #[tokio::test]
    async fn delivers_to_public_destination() {
        let server = CountingServer::spawn().await;

        for uri in [
            format!("http://{}/", server.addr()),
            format!("http://localhost:{}/", server.port()),
        ] {
            let client = public_loopback_client(&ProxyConfig::default(), None);
            let (sink, _) = config(&uri)
                .build_with_client(client, SinkContext::default())
                .await
                .unwrap();
            let status = send_event(LogEvent::from("hello"), sink).await;
            assert_eq!(status, BatchStatus::Delivered, "{uri}");
        }
        assert_eq!(server.accepted(), 2);
    }

    #[tokio::test]
    async fn delivers_to_private_destination_through_public_proxy() {
        // The proxy dials the destination from its own network, so a proxied destination
        // is not checked, even an internal literal.
        let proxy = CountingServer::spawn().await;
        let client =
            public_loopback_client(&proxy_config(&format!("http://{}", proxy.addr())), None);
        let (sink, _) = config("http://10.1.2.3/frames")
            .build_with_client(client, SinkContext::default())
            .await
            .unwrap();

        let status = send_event(LogEvent::from("hello"), sink).await;

        assert_eq!(status, BatchStatus::Delivered);
        assert_eq!(
            proxy.request_lines(),
            ["POST http://10.1.2.3/frames HTTP/1.1"]
        );
    }

    #[tokio::test]
    async fn delivers_through_public_connect_proxy() {
        let (accepted, proxy) = spawn_connect_proxy().await;
        let server = spawn_tls_server().await;
        let tls = MaybeTlsSettings::tls_client(Some(&TlsConfig {
            ca_file: Some(TEST_PEM_CA_PATH.into()),
            ..Default::default()
        }))
        .unwrap();
        let client = public_loopback_client(&proxy_config(&format!("http://{proxy}")), tls);
        let uri = format!("https://localhost:{}/", server.port());
        let (sink, _) = config(&uri)
            .build_with_client(client, SinkContext::default())
            .await
            .unwrap();

        let status = send_event(LogEvent::from("hello"), sink).await;

        assert_eq!(status, BatchStatus::Delivered);
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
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
        let uri = format!("http://127.0.0.1:{}/", server.port());
        let (sink, _) = config(&uri)
            .build_with_client(client, SinkContext::default())
            .await
            .unwrap();

        let status = send_event(LogEvent::from("hello"), sink).await;

        assert_eq!(status, BatchStatus::Delivered);
        assert_eq!(server.accepted(), 1);
        assert_eq!(would_block_total(), 1.0);
        assert_eq!(blocked_total(), 0.0);
    }

    #[tokio::test]
    async fn allow_internal_destinations_delivers_to_loopback() {
        let server = CountingServer::spawn().await;
        let uri = format!("http://127.0.0.1:{}/", server.port());
        let config = config_with("allow_internal_destinations = true", &uri);
        let (sink, _) = config.build(SinkContext::default()).await.unwrap();

        let status = send_event(LogEvent::from("hello"), sink).await;

        assert_eq!(status, BatchStatus::Delivered);
        assert_eq!(server.accepted(), 1);
    }
}
