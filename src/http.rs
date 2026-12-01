#![allow(missing_docs)]
use crate::mezmo_env_config;
use std::{
    collections::HashMap,
    fmt,
    net::SocketAddr,
    task::{Context, Poll},
    time::Duration,
};

use futures::future::BoxFuture;
use headers::{Authorization, HeaderMapExt};
use http::{
    HeaderMap, Request, Response, Uri, Version, header::HeaderValue, request::Builder,
    uri::InvalidUri,
};
use hyper::{
    body::{Body, HttpBody},
    client,
    client::Client,
};
use hyper_openssl::HttpsConnector;
use hyper_proxy::ProxyConnector;
use rand::Rng;
use serde_with::serde_as;
use snafu::{ResultExt, Snafu};
use tokio::time::Instant;
use tower::{Layer, Service};
use tower_http::{
    classify::{ServerErrorsAsFailures, SharedClassifier},
    trace::TraceLayer,
};
use tracing::{Instrument, Span};
use vector_lib::{configurable::configurable_component, sensitive_string::SensitiveString};
use vrl::value::Value;

#[cfg(feature = "aws-core")]
use crate::aws::AwsAuthentication;
use crate::{
    config::ProxyConfig,
    internal_events::{HttpServerRequestReceived, HttpServerResponseSent, http_client},
    mezmo::user_trace::UserLoggingError,
    ssrf::{BlockedAddressError, GuardMode, GuardPolicy, GuardedConnector, GuardedResolver},
    tls::{MaybeTlsSettings, TlsError, tls_connector_builder},
};

pub mod status {
    pub const FORBIDDEN: u16 = 403;
    pub const NOT_FOUND: u16 = 404;
    pub const TOO_MANY_REQUESTS: u16 = 429;
}

#[derive(Debug, Snafu)]
#[snafu(visibility(pub(crate)))]
pub enum HttpError {
    #[snafu(display("Failed to build TLS connector: {}", source))]
    BuildTlsConnector { source: TlsError },
    #[snafu(display("Failed to build HTTPS connector: {}", source))]
    MakeHttpsConnector { source: openssl::error::ErrorStack },
    #[snafu(display("Failed to build Proxy connector: {}", source))]
    MakeProxyConnector { source: InvalidUri },
    #[snafu(display("Failed to make HTTP(S) request: {}", source))]
    CallRequest { source: hyper::Error },
    #[snafu(display("Failed to build HTTP request: {}", source))]
    BuildRequest { source: http::Error },
    #[snafu(display("Blocked request to restricted address: {}", host))]
    BlockedAddress { host: String },
}

impl HttpError {
    pub const fn is_retriable(&self) -> bool {
        match self {
            HttpError::BuildRequest { .. } | HttpError::MakeProxyConnector { .. } => false,
            // Retrying cannot help: the address is in a range this client may never
            // reach, and that set does not change at runtime.
            HttpError::BlockedAddress { .. } => false,
            HttpError::CallRequest { .. }
            | HttpError::BuildTlsConnector { .. }
            | HttpError::MakeHttpsConnector { .. } => true,
        }
    }
}

/// Whether an [`HttpClient`] rejects connections to internal addresses.
///
/// Endpoints that come from user configuration are guarded; internal plumbing is not,
/// since components like the `mezmo` sink legitimately dial a ClusterIP.
///
/// Defaults to [`SsrfGuard::Enabled`] so that anything deserialized from a user-supplied
/// config is guarded whether or not it thought to ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SsrfGuard {
    /// Reject loopback, link-local, private, and reserved destinations.
    #[default]
    Enabled,
    /// Permit any destination.
    Disabled,
}

impl UserLoggingError for HttpError {
    fn log_msg(&self) -> Option<Value> {
        Some(self.to_string().into())
    }
}

pub type HttpClientFuture = <HttpClient as Service<http::Request<Body>>>::Future;

/// The connector every `HttpClient` is built on. Guarded and unguarded clients share this
/// one type; the guard mode is a runtime setting. See [`crate::ssrf`].
pub type VectorHttpConnector = GuardedConnector;
type HttpProxyConnector = ProxyConnector<HttpsConnector<VectorHttpConnector>>;

pub struct HttpClient<B = Body> {
    client: Client<HttpProxyConnector, B>,
    guard: GuardPolicy,
    proxy_connector: HttpProxyConnector,
    user_agent: HeaderValue,
}

impl<B> HttpClient<B>
where
    B: fmt::Debug + HttpBody + Send + 'static,
    B::Data: Send,
    B::Error: Into<crate::Error>,
{
    pub fn new(
        tls_settings: impl Into<MaybeTlsSettings>,
        proxy_config: &ProxyConfig,
    ) -> Result<HttpClient<B>, HttpError> {
        HttpClient::new_with_custom_client(tls_settings, proxy_config, &mut Client::builder())
    }

    /// Builds a client for endpoints that come from user configuration.
    ///
    /// Connections to loopback, link-local, private, and reserved addresses are rejected.
    /// A hostname is checked at resolution time, which is what makes this resistant to DNS
    /// rebinding: the address that gets validated is the address that gets dialed. An IP
    /// literal is checked in the connector before dialing. Both checks apply to every
    /// connection the client opens, including the one to a proxy. On a local-deploy agent
    /// the guard is [`GuardMode::Off`]; see [`crate::ssrf::process_mode`].
    ///
    /// Use this for any component whose destination URL is attacker-controlled. Do not use
    /// it for internal plumbing (the `mezmo` sink talks to a ClusterIP, for example), which
    /// legitimately needs to reach those ranges.
    pub fn new_guarded(
        tls_settings: impl Into<MaybeTlsSettings>,
        proxy_config: &ProxyConfig,
    ) -> Result<HttpClient<B>, HttpError> {
        HttpClient::new_with_guard(tls_settings, proxy_config, GuardMode::Enforce)
    }

    /// Builds a client whose guard runs in `mode`, or [`GuardMode::Off`] on a local-deploy
    /// agent. See [`crate::ssrf::process_mode`].
    pub fn new_with_guard(
        tls_settings: impl Into<MaybeTlsSettings>,
        proxy_config: &ProxyConfig,
        mode: GuardMode,
    ) -> Result<HttpClient<B>, HttpError> {
        HttpClient::build(
            tls_settings,
            proxy_config,
            &mut Client::builder(),
            GuardedResolver::new(crate::ssrf::process_mode(mode)),
        )
    }

    /// Builds a client on `resolver`, whose mode is used as given.
    #[cfg(test)]
    pub(crate) fn new_with_resolver(
        tls_settings: impl Into<MaybeTlsSettings>,
        proxy_config: &ProxyConfig,
        resolver: GuardedResolver,
    ) -> Result<HttpClient<B>, HttpError> {
        HttpClient::build(tls_settings, proxy_config, &mut Client::builder(), resolver)
    }

    pub fn new_with_custom_client(
        tls_settings: impl Into<MaybeTlsSettings>,
        proxy_config: &ProxyConfig,
        client_builder: &mut client::Builder,
    ) -> Result<HttpClient<B>, HttpError> {
        HttpClient::build(
            tls_settings,
            proxy_config,
            client_builder,
            GuardedResolver::new(GuardMode::Off),
        )
    }

    fn build(
        tls_settings: impl Into<MaybeTlsSettings>,
        proxy_config: &ProxyConfig,
        client_builder: &mut client::Builder,
        resolver: GuardedResolver,
    ) -> Result<HttpClient<B>, HttpError> {
        let guard = resolver.policy().clone();
        let proxy_connector =
            build_proxy_connector_with_resolver(tls_settings.into(), proxy_config, resolver)?;
        let client = client_builder.build(proxy_connector.clone());

        let version = crate::get_version();
        let user_agent = mezmo_env_config!("MEZMO_HTTP_USER_AGENT", "Mezmo".to_string());
        let user_agent = HeaderValue::from_str(&format!("{user_agent}/{version}"))
            .expect("Invalid header value for version!");

        Ok(HttpClient {
            client,
            guard,
            proxy_connector,
            user_agent,
        })
    }

    pub fn send(
        &self,
        mut request: Request<B>,
    ) -> BoxFuture<'static, Result<http::Response<Body>, HttpError>> {
        let span = tracing::info_span!("http");
        let _enter = span.enter();

        // The connector rejects a restricted literal too. Rejecting it here as well skips
        // the request and warning events a doomed request would emit. A proxied request
        // dials the proxy rather than the URI host, so it is left to the connector.
        if self.guard.mode() == GuardMode::Enforce
            && let Some(host) = request.uri().host()
            && !self.is_proxied(request.uri())
            && let Err(blocked) = self.guard.check_literal(host)
        {
            return Box::pin(std::future::ready(Err(HttpError::BlockedAddress {
                host: blocked.host().to_owned(),
            })));
        }

        default_request_headers(&mut request, &self.user_agent);
        self.maybe_add_proxy_headers(&mut request);

        emit!(http_client::AboutToSendHttpRequest { request: &request });

        let response = self.client.request(request);

        let fut = async move {
            // Capture the time right before we issue the request.
            // Request doesn't start the processing until we start polling it.
            let before = std::time::Instant::now();

            // Send request and wait for the result.
            let response_result = response.await;

            // Compute the roundtrip time it took to send the request and get
            // the response or error.
            let roundtrip = before.elapsed();

            // Handle the errors and extract the response.
            let response = match response_result {
                Ok(response) => response,
                Err(error) => {
                    if let Some(blocked) = BlockedAddressError::find_in(&error) {
                        return Err(HttpError::BlockedAddress {
                            host: blocked.host().to_owned(),
                        });
                    }
                    // Emit the error into the internal events system.
                    emit!(http_client::GotHttpWarning {
                        error: &error,
                        roundtrip
                    });
                    return Err(HttpError::CallRequest { source: error });
                }
            };

            // Emit the response into the internal events system.
            emit!(http_client::GotHttpResponse {
                response: &response,
                roundtrip
            });
            Ok(response)
        }
        .instrument(span.clone().or_current());

        Box::pin(fut)
    }

    fn is_proxied(&self, uri: &Uri) -> bool {
        self.proxy_connector
            .proxies()
            .iter()
            .any(|proxy| proxy.intercept().matches(uri))
    }

    fn maybe_add_proxy_headers(&self, request: &mut Request<B>) {
        if let Some(proxy_headers) = self.proxy_connector.http_headers(request.uri()) {
            for (k, v) in proxy_headers {
                let request_headers = request.headers_mut();
                if !request_headers.contains_key(k) {
                    request_headers.insert(k, v.into());
                }
            }
        }
    }
}

pub fn build_proxy_connector(
    tls_settings: MaybeTlsSettings,
    proxy_config: &ProxyConfig,
) -> Result<ProxyConnector<HttpsConnector<VectorHttpConnector>>, HttpError> {
    build_proxy_connector_with_resolver(
        tls_settings,
        proxy_config,
        GuardedResolver::new(GuardMode::Off),
    )
}

fn build_proxy_connector_with_resolver(
    tls_settings: MaybeTlsSettings,
    proxy_config: &ProxyConfig,
    resolver: GuardedResolver,
) -> Result<ProxyConnector<HttpsConnector<VectorHttpConnector>>, HttpError> {
    // Create dedicated TLS connector for the proxied connection with user TLS settings.
    let tls = tls_connector_builder(&tls_settings)
        .context(BuildTlsConnectorSnafu)?
        .build();
    let https = build_tls_connector_with_resolver(resolver, tls_settings)?;
    let mut proxy = ProxyConnector::new(https).unwrap();
    // Make proxy connector aware of user TLS settings by setting the TLS connector:
    // https://github.com/vectordotdev/vector/issues/13683
    proxy.set_tls(Some(tls));
    proxy_config
        .configure(&mut proxy)
        .context(MakeProxyConnectorSnafu)?;
    Ok(proxy)
}

pub fn build_tls_connector(
    tls_settings: MaybeTlsSettings,
) -> Result<HttpsConnector<VectorHttpConnector>, HttpError> {
    build_tls_connector_with_resolver(GuardedResolver::new(GuardMode::Off), tls_settings)
}

fn build_tls_connector_with_resolver(
    resolver: GuardedResolver,
    tls_settings: MaybeTlsSettings,
) -> Result<HttpsConnector<VectorHttpConnector>, HttpError> {
    let http = GuardedConnector::from(resolver);

    let tls = tls_connector_builder(&tls_settings).context(BuildTlsConnectorSnafu)?;
    let mut https = HttpsConnector::with_connector(http, tls).context(MakeHttpsConnectorSnafu)?;

    let settings = tls_settings.tls().cloned();
    https.set_callback(move |c, _uri| {
        if let Some(settings) = &settings {
            settings.apply_connect_configuration(c)
        } else {
            Ok(())
        }
    });
    Ok(https)
}

fn default_request_headers<B>(request: &mut Request<B>, user_agent: &HeaderValue) {
    if !request.headers().contains_key("User-Agent") {
        request
            .headers_mut()
            .insert("User-Agent", user_agent.clone());
    }

    if !request.headers().contains_key("Accept-Encoding") {
        // hardcoding until we support compressed responses:
        // https://github.com/vectordotdev/vector/issues/5440
        request
            .headers_mut()
            .insert("Accept-Encoding", HeaderValue::from_static("identity"));
    }
}

impl<B> Service<Request<B>> for HttpClient<B>
where
    B: fmt::Debug + HttpBody + Send + 'static,
    B::Data: Send,
    B::Error: Into<crate::Error> + Send,
{
    type Response = http::Response<Body>;
    type Error = HttpError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        self.send(request)
    }
}

impl<B> Clone for HttpClient<B> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            guard: self.guard.clone(),
            proxy_connector: self.proxy_connector.clone(),
            user_agent: self.user_agent.clone(),
        }
    }
}

impl<B> fmt::Debug for HttpClient<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient")
            .field("client", &self.client)
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

/// Configuration of the authentication strategy for HTTP requests.
///
/// HTTP authentication should be used with HTTPS only, as the authentication credentials are passed as an
/// HTTP header without any additional encryption beyond what is provided by the transport itself.
#[configurable_component]
#[derive(Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "strategy")]
#[configurable(metadata(docs::enum_tag_description = "The authentication strategy to use."))]
pub enum Auth {
    /// Basic authentication.
    ///
    /// The username and password are concatenated and encoded using [base64][base64].
    ///
    /// [base64]: https://en.wikipedia.org/wiki/Base64
    Basic {
        /// The basic authentication username.
        #[configurable(metadata(docs::examples = "${USERNAME}"))]
        #[configurable(metadata(docs::examples = "username"))]
        user: String,

        /// The basic authentication password.
        #[configurable(metadata(docs::examples = "${PASSWORD}"))]
        #[configurable(metadata(docs::examples = "password"))]
        password: SensitiveString,
    },

    /// Bearer authentication.
    ///
    /// The bearer token value (OAuth2, JWT, etc.) is passed as-is.
    Bearer {
        /// The bearer authentication token.
        token: SensitiveString,
    },

    #[cfg(feature = "aws-core")]
    /// AWS authentication.
    Aws {
        /// The AWS authentication configuration.
        auth: AwsAuthentication,

        /// The AWS service name to use for signing.
        service: String,
    },

    /// Custom Authorization Header Value, will be inserted into the headers as `Authorization: < value >`
    Custom {
        /// Custom string value of the Authorization header
        #[configurable(metadata(docs::examples = "${AUTH_HEADER_VALUE}"))]
        #[configurable(metadata(docs::examples = "CUSTOM_PREFIX ${TOKEN}"))]
        value: String,
    },
}

pub trait MaybeAuth: Sized {
    fn choose_one(&self, other: &Self) -> crate::Result<Self>;
}

impl MaybeAuth for Option<Auth> {
    fn choose_one(&self, other: &Self) -> crate::Result<Self> {
        if self.is_some() && other.is_some() {
            Err("Two authorization credentials was provided.".into())
        } else {
            Ok(self.clone().or_else(|| other.clone()))
        }
    }
}

impl Auth {
    pub fn apply<B>(&self, req: &mut Request<B>) {
        self.apply_headers_map(req.headers_mut())
    }

    pub fn apply_builder(&self, mut builder: Builder) -> Builder {
        if let Some(map) = builder.headers_mut() {
            self.apply_headers_map(map)
        }
        builder
    }

    pub fn apply_headers_map(&self, map: &mut HeaderMap) {
        match &self {
            Auth::Basic { user, password } => {
                let auth = Authorization::basic(user.as_str(), password.inner());
                map.typed_insert(auth);
            }
            Auth::Bearer { token } => match Authorization::bearer(token.inner()) {
                Ok(auth) => map.typed_insert(auth),
                Err(error) => error!(message = "Invalid bearer token.", token = %token, %error),
            },
            Auth::Custom { value } => {
                // The value contains just the value for the Authorization header
                // Expected format: "SSWS token123" or "Bearer token123", etc.
                match HeaderValue::from_str(value) {
                    Ok(header_val) => {
                        map.insert(http::header::AUTHORIZATION, header_val);
                    }
                    Err(error) => {
                        error!(message = "Invalid custom auth header value.", value = %value, %error)
                    }
                }
            }
            #[cfg(feature = "aws-core")]
            _ => {}
        }
    }
}

pub fn get_http_scheme_from_uri(uri: &Uri) -> &'static str {
    // If there's no scheme, we just use "http" since it provides the most semantic relevance without inadvertently
    // implying things it can't know i.e. returning "https" when we're not actually sure HTTPS was used.
    uri.scheme_str().map_or("http", |scheme| match scheme {
        "http" => "http",
        "https" => "https",
        // `http::Uri` ensures that we always get "http" or "https" if the URI is created with a well-formed scheme, but
        // it also supports arbitrary schemes, which is where we bomb out down here, since we can't generate a static
        // string for an arbitrary input string... and anything other than "http" and "https" makes no sense for an HTTP
        // client anyways.
        s => panic!("invalid URI scheme for HTTP client: {s}"),
    })
}

/// Builds a [TraceLayer] configured for a HTTP server.
///
/// This layer emits HTTP specific telemetry for requests received, responses sent, and handler duration.
pub fn build_http_trace_layer<T, U>(
    span: Span,
) -> TraceLayer<
    SharedClassifier<ServerErrorsAsFailures>,
    impl Fn(&Request<T>) -> Span + Clone,
    impl Fn(&Request<T>, &Span) + Clone,
    impl Fn(&Response<U>, Duration, &Span) + Clone,
    (),
    (),
    (),
> {
    TraceLayer::new_for_http()
        .make_span_with(move |request: &Request<T>| {
            // This is an error span so that the labels are always present for metrics.
            error_span!(
               parent: &span,
               "http-request",
               method = %request.method(),
               path = %request.uri().path(),
            )
        })
        .on_request(Box::new(|_request: &Request<T>, _span: &Span| {
            emit!(HttpServerRequestReceived);
        }))
        .on_response(|response: &Response<U>, latency: Duration, _span: &Span| {
            emit!(HttpServerResponseSent { response, latency });
        })
        .on_failure(())
        .on_body_chunk(())
        .on_eos(())
}

/// Configuration of HTTP server keepalive parameters.
#[serde_as]
#[configurable_component]
#[derive(Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct KeepaliveConfig {
    /// The maximum amount of time a connection may exist before it is closed by sending
    /// a `Connection: close` header on the HTTP response. Set this to a large value like
    /// `100000000` to "disable" this feature
    ///
    ///
    /// Only applies to HTTP/0.9, HTTP/1.0, and HTTP/1.1 requests.
    ///
    /// A random jitter configured by `max_connection_age_jitter_factor` is added
    /// to the specified duration to spread out connection storms.
    #[serde(default = "default_max_connection_age")]
    #[configurable(metadata(docs::examples = 600))]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::human_name = "Maximum Connection Age"))]
    pub max_connection_age_secs: Option<u64>,

    /// The factor by which to jitter the `max_connection_age_secs` value.
    ///
    /// A value of 0.1 means that the actual duration will be between 90% and 110% of the
    /// specified maximum duration.
    #[serde(default = "default_max_connection_age_jitter_factor")]
    #[configurable(validation(range(min = 0.0, max = 1.0)))]
    pub max_connection_age_jitter_factor: f64,
}

const fn default_max_connection_age() -> Option<u64> {
    Some(300) // 5 minutes
}

const fn default_max_connection_age_jitter_factor() -> f64 {
    0.1
}

impl Default for KeepaliveConfig {
    fn default() -> Self {
        Self {
            max_connection_age_secs: default_max_connection_age(),
            max_connection_age_jitter_factor: default_max_connection_age_jitter_factor(),
        }
    }
}

/// A layer that limits the maximum duration of a client connection. It does so by adding a
/// `Connection: close` header to the response if `max_connection_duration` time has elapsed
/// since `start_reference`.
///
/// **Notes:**
/// - This is intended to be used in a Hyper server (or similar) that will automatically close
///   the connection after a response with a `Connection: close` header is sent.
/// - This layer assumes that it is instantiated once per connection, which is true within the
///   Hyper framework.
pub struct MaxConnectionAgeLayer {
    start_reference: Instant,
    max_connection_age: Duration,
    peer_addr: SocketAddr,
}

impl MaxConnectionAgeLayer {
    pub fn new(max_connection_age: Duration, jitter_factor: f64, peer_addr: SocketAddr) -> Self {
        Self {
            start_reference: Instant::now(),
            max_connection_age: Self::jittered_duration(max_connection_age, jitter_factor),
            peer_addr,
        }
    }

    fn jittered_duration(duration: Duration, jitter_factor: f64) -> Duration {
        // Ensure the jitter_factor is between 0.0 and 1.0
        let jitter_factor = jitter_factor.clamp(0.0, 1.0);
        // Generate a random jitter factor between `1 - jitter_factor`` and `1 + jitter_factor`.
        let mut rng = rand::rng();
        let random_jitter_factor = rng.random_range(-jitter_factor..=jitter_factor) + 1.;
        duration.mul_f64(random_jitter_factor)
    }
}

impl<S> Layer<S> for MaxConnectionAgeLayer
where
    S: Service<Request<Body>, Response = Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Service = MaxConnectionAgeService<S>;

    fn layer(&self, service: S) -> Self::Service {
        MaxConnectionAgeService {
            service,
            start_reference: self.start_reference,
            max_connection_age: self.max_connection_age,
            peer_addr: self.peer_addr,
        }
    }
}

/// A service that limits the maximum age of a client connection. It does so by adding a
/// `Connection: close` header to the response if `max_connection_age` time has elapsed
/// since `start_reference`.
///
/// **Notes:**
/// - This is intended to be used in a Hyper server (or similar) that will automatically close
///   the connection after a response with a `Connection: close` header is sent.
/// - This service assumes that it is instantiated once per connection, which is true within the
///   Hyper framework.
#[derive(Clone)]
pub struct MaxConnectionAgeService<S> {
    service: S,
    start_reference: Instant,
    max_connection_age: Duration,
    peer_addr: SocketAddr,
}

impl<S, E> Service<Request<Body>> for MaxConnectionAgeService<S>
where
    S: Service<Request<Body>, Response = Response<Body>, Error = E> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = E;
    type Future = BoxFuture<'static, Result<Self::Response, E>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let start_reference = self.start_reference;
        let max_connection_age = self.max_connection_age;
        let peer_addr = self.peer_addr;
        let version = req.version();
        let future = self.service.call(req);
        Box::pin(async move {
            let mut response = future.await?;
            match version {
                Version::HTTP_09 | Version::HTTP_10 | Version::HTTP_11 => {
                    if start_reference.elapsed() >= max_connection_age {
                        debug!(
                            message = "Closing connection due to max connection age.",
                            ?max_connection_age,
                            connection_age = ?start_reference.elapsed(),
                            ?peer_addr,
                        );
                        // Tell the client to close this connection.
                        // Hyper will automatically close the connection after the response is sent.
                        response.headers_mut().insert(
                            hyper::header::CONNECTION,
                            hyper::header::HeaderValue::from_static("close"),
                        );
                    }
                }
                // TODO need to send GOAWAY frame
                Version::HTTP_2 => (),
                // TODO need to send GOAWAY frame
                Version::HTTP_3 => (),
                _ => (),
            }
            Ok(response)
        })
    }
}

/// The type of a query parameter's value, determines if it's treated as a plain string or a VRL expression.
#[configurable_component]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    /// The parameter value is a plain string.
    #[default]
    String,
    /// The parameter value is a VRL expression that is evaluated before each request.
    Vrl,
}

impl ParamType {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Represents a query parameter value, which can be a simple string or a typed object
/// indicating whether the value is a string or a VRL expression.
#[configurable_component]
#[derive(Clone, Debug, Eq, PartialEq)]
#[serde(untagged)]
pub enum ParameterValue {
    /// A simple string value. For backwards compatibility.
    String(String),
    /// A value with an explicit type.
    Typed {
        /// The raw value of the parameter.
        value: String,
        /// The parameter type, indicating how the `value` should be treated.
        #[serde(
            default,
            skip_serializing_if = "ParamType::is_default",
            rename = "type"
        )]
        r#type: ParamType,
    },
}

impl ParameterValue {
    /// Returns true if the parameter is a VRL expression.
    pub const fn is_vrl(&self) -> bool {
        match self {
            ParameterValue::String(_) => false,
            ParameterValue::Typed { r#type, .. } => matches!(r#type, ParamType::Vrl),
        }
    }

    /// Returns the raw string value of the parameter.
    #[allow(clippy::missing_const_for_fn)]
    pub fn value(&self) -> &str {
        match self {
            ParameterValue::String(s) => s,
            ParameterValue::Typed { value, .. } => value,
        }
    }

    /// Consumes the `ParameterValue` and returns the owned raw string value.
    pub fn into_value(self) -> String {
        match self {
            ParameterValue::String(s) => s,
            ParameterValue::Typed { value, .. } => value,
        }
    }
}

/// Configuration of the query parameter value for HTTP requests.
#[configurable_component]
#[derive(Clone, Debug, Eq, PartialEq)]
#[serde(untagged)]
#[configurable(metadata(docs::enum_tag_description = "Query parameter value"))]
pub enum QueryParameterValue {
    /// Query parameter with single value
    SingleParam(ParameterValue),
    /// Query parameter with multiple values
    MultiParams(Vec<ParameterValue>),
}

impl QueryParameterValue {
    /// Returns an iterator over the contained `ParameterValue`s.
    pub fn iter(&self) -> impl Iterator<Item = &ParameterValue> {
        match self {
            QueryParameterValue::SingleParam(param) => std::slice::from_ref(param).iter(),
            QueryParameterValue::MultiParams(params) => params.iter(),
        }
    }

    /// Convert to `Vec<ParameterValue>` for owned iteration.
    fn into_vec(self) -> Vec<ParameterValue> {
        match self {
            QueryParameterValue::SingleParam(param) => vec![param],
            QueryParameterValue::MultiParams(params) => params,
        }
    }
}

// Implement IntoIterator for owned QueryParameterValue
impl IntoIterator for QueryParameterValue {
    type Item = ParameterValue;
    type IntoIter = std::vec::IntoIter<ParameterValue>;

    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

pub type QueryParameters = HashMap<String, QueryParameterValue>;

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        convert::Infallible,
        net::{IpAddr, Ipv4Addr},
        sync::{Mutex, atomic::Ordering},
    };

    use hyper::{
        Server, client::connect::dns::Name, server::conn::AddrStream, service::make_service_fn,
    };
    use proptest::prelude::*;
    use tower::ServiceBuilder;

    use super::*;
    use crate::{
        test_util::{
            addr::{PortGuard, next_addr},
            ssrf::{
                CountingServer, blocked_total, loopback_is_public, spawn_connect_proxy,
                spawn_tls_server, would_block_total,
            },
            wait_for_tcp,
        },
        tls::TlsConfig,
    };

    /// Serves 200 on a loopback address. Stands in for any internal service a
    /// user-supplied endpoint must not be able to reach. The returned guard holds the
    /// port reservation and must be kept alive for the duration of the test.
    async fn spawn_loopback_server() -> (PortGuard, SocketAddr) {
        let (guard, addr) = next_addr();
        let make_svc = make_service_fn(|_: &AddrStream| async {
            Ok::<_, Infallible>(tower::service_fn(|_req: Request<Body>| async {
                Ok::<Response<Body>, Infallible>(Response::new(Body::from("internal")))
            }))
        });
        tokio::spawn(async move {
            Server::bind(&addr).serve(make_svc).await.unwrap();
        });
        wait_for_tcp(addr).await;
        (guard, addr)
    }

    fn get(uri: &str) -> Request<Body> {
        Request::get(uri).body(Body::empty()).unwrap()
    }

    fn proxy_config(proxy: &str, no_proxy: &[&str]) -> ProxyConfig {
        serde_json::from_value(serde_json::json!({
            "http": proxy,
            "https": proxy,
            "no_proxy": no_proxy,
        }))
        .unwrap()
    }

    /// The whole error chain, since a connector failure surfaces nested inside
    /// `hyper::Error`.
    fn error_chain(err: &dyn std::error::Error) -> String {
        let mut chain = err.to_string();
        let mut source = err.source();
        while let Some(err) = source {
            chain.push_str(&format!(": {err}"));
            source = err.source();
        }
        chain
    }

    #[tokio::test]
    async fn guarded_client_blocks_ip_literal() {
        let (_guard, addr) = spawn_loopback_server().await;

        // An IP-literal URI never reaches the resolver, so this exercises the check in
        // `send`. This is the shape of the original report's first attempt.
        let req = Request::get(format!("http://{addr}/"))
            .body(Body::empty())
            .unwrap();
        let err = HttpClient::new_guarded(None, &ProxyConfig::default())
            .unwrap()
            .send(req)
            .await
            .expect_err("loopback literal must be blocked");

        assert!(matches!(err, HttpError::BlockedAddress { .. }), "{err:?}");
        // Retrying a blocked address can never succeed.
        assert!(!err.is_retriable());
    }

    #[tokio::test]
    async fn guarded_client_blocks_name_resolving_to_internal_address() {
        let server = CountingServer::spawn().await;

        // `localhost` resolves to loopback, which is the same thing a rebinding hostname
        // does at poll time: the connector asks the resolver, and the answer is internal.
        // Blocking here is what a save-time check cannot do.
        let err = HttpClient::new_guarded(None, &ProxyConfig::default())
            .unwrap()
            .send(get(&format!("http://localhost:{}/", server.port())))
            .await
            .expect_err("a name resolving to loopback must be blocked");

        match &err {
            HttpError::BlockedAddress { host } => assert_eq!(host, "localhost"),
            _ => panic!("expected BlockedAddress, got: {}", error_chain(&err)),
        }
        assert!(!err.is_retriable());
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn guarded_client_blocks_ip_literal_proxy() {
        let proxy = CountingServer::spawn().await;
        let proxy_config = proxy_config(&format!("http://{}", proxy.addr()), &[]);
        let client = HttpClient::new_guarded(None, &proxy_config).unwrap();

        // hyper dials an IP-literal proxy without asking the resolver, for both a plain
        // HTTP request and an HTTPS `CONNECT` tunnel.
        for uri in ["http://example.com/", "https://example.com/"] {
            let err = client
                .send(get(uri))
                .await
                .expect_err("a loopback proxy must be blocked");

            match &err {
                HttpError::BlockedAddress { host } => assert_eq!(host, "127.0.0.1"),
                _ => panic!("{uri}: expected BlockedAddress, got: {}", error_chain(&err)),
            }
        }
        assert_eq!(proxy.accepted(), 0);
    }

    #[tokio::test]
    async fn guarded_client_blocks_proxy_name_resolving_to_internal_address() {
        let proxy = CountingServer::spawn().await;
        let proxy_config = proxy_config(&format!("http://localhost:{}", proxy.port()), &[]);

        let err = HttpClient::new_guarded(None, &proxy_config)
            .unwrap()
            .send(get("http://example.com/"))
            .await
            .expect_err("a proxy resolving to loopback must be blocked");

        match &err {
            HttpError::BlockedAddress { host } => assert_eq!(host, "localhost"),
            _ => panic!("expected BlockedAddress, got: {}", error_chain(&err)),
        }
        assert_eq!(proxy.accepted(), 0);
    }

    #[tokio::test]
    async fn guarded_client_dials_no_proxy_host_directly_and_guards_it() {
        let proxy = CountingServer::spawn().await;
        let server = CountingServer::spawn().await;

        // The proxy and the destination use different host spellings, so the host in the
        // error shows which of the two was dialed.
        let cases = [
            (
                format!("http://127.0.0.1:{}", proxy.port()),
                "localhost",
                format!("http://localhost:{}/", server.port()),
                "localhost",
            ),
            (
                format!("http://localhost:{}", proxy.port()),
                "127.0.0.0/8",
                format!("http://127.0.0.1:{}/", server.port()),
                "127.0.0.1",
            ),
        ];

        for (proxy_uri, no_proxy, uri, expected_host) in cases {
            let err = HttpClient::new_guarded(None, &proxy_config(&proxy_uri, &[no_proxy]))
                .unwrap()
                .send(get(&uri))
                .await
                .expect_err("a no_proxy destination in a restricted range must be blocked");

            match &err {
                HttpError::BlockedAddress { host } => assert_eq!(host, expected_host),
                _ => panic!("{uri}: expected BlockedAddress, got: {}", error_chain(&err)),
            }
        }
        assert_eq!(proxy.accepted(), 0);
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn unguarded_client_still_reaches_internal_addresses() {
        let (_guard, addr) = spawn_loopback_server().await;

        // Internal plumbing (the `mezmo` sink dialing a ClusterIP, say) must be
        // unaffected. This is also the control for the two tests above: it proves they
        // fail because of the guard and not because the server is unreachable.
        for uri in [
            format!("http://{addr}/"),
            format!("http://localhost:{}/", addr.port()),
        ] {
            let req = Request::get(&uri).body(Body::empty()).unwrap();
            let response = HttpClient::new(None, &ProxyConfig::default())
                .unwrap()
                .send(req)
                .await
                .unwrap_or_else(|err| panic!("{uri} must be reachable: {err:?}"));

            assert_eq!(response.status(), hyper::StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn guarded_client_reaches_public_addresses() {
        // The guard must only remove internal destinations. A public name still resolves
        // and connects; we only assert the guard does not reject it before dialing.
        let req = Request::get("http://example.com/")
            .body(Body::empty())
            .unwrap();
        let result = HttpClient::new_guarded(None, &ProxyConfig::default())
            .unwrap()
            .send(req)
            .await;

        if let Err(err) = result {
            let chain = error_chain(&err);
            assert!(
                !chain.contains("restricted ranges") && !chain.contains("restricted address"),
                "a public endpoint must not be blocked by the guard, got: {chain}"
            );
        }
    }

    /// A fake lookup that returns each answer in turn. hyper replaces the port.
    fn answers(
        answers: Vec<Vec<IpAddr>>,
    ) -> impl Fn(Name) -> BoxFuture<'static, std::io::Result<Vec<SocketAddr>>> + Send + Sync + 'static
    {
        let answers = Mutex::new(VecDeque::from(answers));
        move |_name| {
            let answer = answers
                .lock()
                .unwrap()
                .pop_front()
                .expect("an answer per lookup");
            let addrs = answer
                .into_iter()
                .map(|ip| SocketAddr::new(ip, 0))
                .collect();
            Box::pin(std::future::ready(Ok(addrs)))
        }
    }

    const LOOPBACK_V4: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    #[tokio::test]
    async fn guarded_client_reaches_public_destination_directly() {
        let server = CountingServer::spawn().await;
        let resolver = GuardedResolver::new(GuardMode::Enforce).with_predicate(loopback_is_public);
        let client =
            HttpClient::new_with_resolver(None, &ProxyConfig::default(), resolver).unwrap();

        for uri in [
            format!("http://{}/", server.addr()),
            format!("http://localhost:{}/", server.port()),
        ] {
            let response = client.send(get(&uri)).await.unwrap();
            assert_eq!(response.status(), hyper::StatusCode::OK, "{uri}");
        }
        assert_eq!(server.accepted(), 2);
    }

    #[tokio::test]
    async fn guarded_client_reaches_private_destination_through_public_proxy() {
        // The proxy dials the destination from its own network, so a proxied
        // destination is not checked here, even an internal literal.
        let proxy = CountingServer::spawn().await;
        let port = proxy.port();

        for proxy_uri in [
            format!("http://127.0.0.1:{port}"),
            format!("http://proxy.test:{port}"),
        ] {
            let resolver = GuardedResolver::new(GuardMode::Enforce)
                .with_predicate(loopback_is_public)
                .with_resolve(answers(vec![vec![LOOPBACK_V4]]));
            let client =
                HttpClient::new_with_resolver(None, &proxy_config(&proxy_uri, &[]), resolver)
                    .unwrap();

            let response = client.send(get("http://10.1.2.3/")).await.unwrap();
            assert_eq!(response.status(), hyper::StatusCode::OK, "{proxy_uri}");
        }

        assert_eq!(proxy.accepted(), 2);
        assert_eq!(
            proxy.request_lines(),
            [
                "GET http://10.1.2.3/ HTTP/1.1",
                "GET http://10.1.2.3/ HTTP/1.1"
            ]
        );
    }

    #[tokio::test]
    async fn guarded_client_tunnels_through_public_connect_proxy() {
        let (accepted, proxy) = spawn_connect_proxy().await;
        let server = spawn_tls_server().await;
        let tls = MaybeTlsSettings::tls_client(Some(&TlsConfig {
            ca_file: Some(crate::tls::TEST_PEM_CA_PATH.into()),
            ..Default::default()
        }))
        .unwrap();
        let resolver = GuardedResolver::new(GuardMode::Enforce).with_predicate(loopback_is_public);
        let client = HttpClient::new_with_resolver(
            tls,
            &proxy_config(&format!("http://{proxy}"), &[]),
            resolver,
        )
        .unwrap();

        let response = client
            .send(get(&format!("https://localhost:{}/", server.port())))
            .await
            .unwrap_or_else(|err| panic!("{}", error_chain(&err)));

        assert_eq!(response.status(), hyper::StatusCode::OK);
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn guarded_client_rechecks_the_address_after_a_dns_change() {
        // The fake predicate blocks IPv6 only, so the second answer is restricted. It is
        // the same listener seen through an IPv4-mapped address: where the platform
        // routes it, a missing check would show up as a second connection.
        let server = CountingServer::spawn().await;
        let mapped = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        let resolver = GuardedResolver::new(GuardMode::Enforce)
            .with_predicate(|addr| addr.is_ipv6())
            .with_resolve(answers(vec![vec![LOOPBACK_V4], vec![mapped]]));
        let client =
            HttpClient::new_with_resolver(None, &ProxyConfig::default(), resolver).unwrap();
        let uri = format!("http://rebind.test:{}/", server.port());

        let response = client.send(get(&uri)).await.unwrap();
        assert_eq!(response.status(), hyper::StatusCode::OK);

        let err = client
            .send(get(&uri))
            .await
            .expect_err("the second answer is restricted");
        match &err {
            HttpError::BlockedAddress { host } => assert_eq!(host, "rebind.test"),
            _ => panic!("expected BlockedAddress, got: {}", error_chain(&err)),
        }
        assert_eq!(server.accepted(), 1);
    }

    #[tokio::test]
    async fn shadow_client_connects_and_reports_would_be_blocks() {
        crate::test_util::trace_init();
        vector_lib::metrics::init_test();
        let server = CountingServer::spawn().await;
        let proxy = CountingServer::spawn().await;
        let client = HttpClient::new_with_resolver(
            None,
            &ProxyConfig::default(),
            GuardedResolver::new(GuardMode::Shadow),
        )
        .unwrap();
        let proxied = HttpClient::new_with_resolver(
            None,
            &proxy_config(&format!("http://{}", proxy.addr()), &[]),
            GuardedResolver::new(GuardMode::Shadow),
        )
        .unwrap();

        for uri in [
            format!("http://{}/", server.addr()),
            format!("http://localhost:{}/", server.port()),
        ] {
            let response = client.send(get(&uri)).await.unwrap();
            assert_eq!(response.status(), hyper::StatusCode::OK, "{uri}");
        }
        let response = proxied.send(get("http://example.com/")).await.unwrap();
        assert_eq!(response.status(), hyper::StatusCode::OK);

        assert_eq!(server.accepted(), 2);
        assert_eq!(proxy.accepted(), 1);
        assert_eq!(would_block_total(), 3.0);
        assert_eq!(blocked_total(), 0.0);
    }

    #[tokio::test]
    async fn enforce_client_counts_each_blocked_request_once() {
        vector_lib::metrics::init_test();
        let server = CountingServer::spawn().await;
        let proxy = CountingServer::spawn().await;
        let client = HttpClient::new_guarded(None, &ProxyConfig::default()).unwrap();
        let proxied = HttpClient::new_guarded(
            None,
            &proxy_config(&format!("http://{}", proxy.addr()), &[]),
        )
        .unwrap();

        // The literal is caught by the check in `send`, the name by the resolver, and the
        // proxy by the connector.
        for uri in [
            format!("http://{}/", server.addr()),
            format!("http://localhost:{}/", server.port()),
        ] {
            client.send(get(&uri)).await.expect_err("blocked");
        }
        proxied
            .send(get("http://example.com/"))
            .await
            .expect_err("blocked");

        assert_eq!(blocked_total(), 3.0);
        assert_eq!(would_block_total(), 0.0);
        assert_eq!(server.accepted(), 0);
        assert_eq!(proxy.accepted(), 0);
    }

    #[tokio::test]
    async fn unguarded_client_reaches_internal_proxy() {
        let proxy = CountingServer::spawn().await;
        let client = HttpClient::new(
            None,
            &proxy_config(&format!("http://{}", proxy.addr()), &[]),
        )
        .unwrap();

        let response = client.send(get("http://10.1.2.3/")).await.unwrap();

        assert_eq!(response.status(), hyper::StatusCode::OK);
        assert_eq!(proxy.accepted(), 1);
    }

    #[test]
    fn test_default_request_headers_defaults() {
        let user_agent = HeaderValue::from_static("vector");
        let mut request = Request::post("http://example.com").body(()).unwrap();
        default_request_headers(&mut request, &user_agent);
        assert_eq!(
            request.headers().get("Accept-Encoding"),
            Some(&HeaderValue::from_static("identity")),
        );
        assert_eq!(request.headers().get("User-Agent"), Some(&user_agent));
    }

    #[test]
    fn test_default_request_headers_does_not_overwrite() {
        let mut request = Request::post("http://example.com")
            .header("Accept-Encoding", "gzip")
            .header("User-Agent", "foo")
            .body(())
            .unwrap();
        default_request_headers(&mut request, &HeaderValue::from_static("vector"));
        assert_eq!(
            request.headers().get("Accept-Encoding"),
            Some(&HeaderValue::from_static("gzip")),
        );
        assert_eq!(
            request.headers().get("User-Agent"),
            Some(&HeaderValue::from_static("foo"))
        );
    }

    proptest! {
        #[test]
        fn test_jittered_duration(duration_in_secs in 0u64..120, jitter_factor in 0.0..1.0) {
            let duration = Duration::from_secs(duration_in_secs);
            let jittered_duration = MaxConnectionAgeLayer::jittered_duration(duration, jitter_factor);

            // Check properties based on the range of inputs
            if jitter_factor == 0.0 {
                // When jitter_factor is 0, jittered_duration should be equal to the original duration
                prop_assert_eq!(
                    jittered_duration,
                    duration,
                    "jittered_duration {:?} should be equal to duration {:?}",
                    jittered_duration,
                    duration,
                );
            } else if duration_in_secs > 0 {
                // Check the bounds when duration is non-zero and jitter_factor is non-zero
                let lower_bound = duration.mul_f64(1.0 - jitter_factor);
                let upper_bound = duration.mul_f64(1.0 + jitter_factor);
                prop_assert!(
                    jittered_duration >= lower_bound && jittered_duration <= upper_bound,
                    "jittered_duration {:?} should be between {:?} and {:?}",
                    jittered_duration,
                    lower_bound,
                    upper_bound,
                );
            } else {
                // When duration is zero, jittered_duration should also be zero
                prop_assert_eq!(
                    jittered_duration,
                    Duration::from_secs(0),
                    "jittered_duration {:?} should be equal to zero",
                    jittered_duration,
                );
            }
        }
    }

    #[tokio::test]
    async fn test_max_connection_age_service() {
        tokio::time::pause();

        let start_reference = Instant::now();
        let max_connection_age = Duration::from_secs(1);
        let mut service = MaxConnectionAgeService {
            service: tower::service_fn(|_req: Request<Body>| async {
                Ok::<Response<Body>, hyper::Error>(Response::new(Body::empty()))
            }),
            start_reference,
            max_connection_age,
            peer_addr: "1.2.3.4:1234".parse().unwrap(),
        };

        let req = Request::get("http://example.com")
            .body(Body::empty())
            .unwrap();
        let response = service.call(req).await.unwrap();
        assert_eq!(response.headers().get("Connection"), None);

        tokio::time::advance(Duration::from_millis(500)).await;
        let req = Request::get("http://example.com")
            .body(Body::empty())
            .unwrap();
        let response = service.call(req).await.unwrap();
        assert_eq!(response.headers().get("Connection"), None);

        tokio::time::advance(Duration::from_millis(500)).await;
        let req = Request::get("http://example.com")
            .body(Body::empty())
            .unwrap();
        let response = service.call(req).await.unwrap();
        assert_eq!(
            response.headers().get("Connection"),
            Some(&HeaderValue::from_static("close"))
        );
    }

    #[tokio::test]
    async fn test_max_connection_age_service_http2() {
        tokio::time::pause();

        let start_reference = Instant::now();
        let max_connection_age = Duration::from_secs(0);
        let mut service = MaxConnectionAgeService {
            service: tower::service_fn(|_req: Request<Body>| async {
                Ok::<Response<Body>, hyper::Error>(Response::new(Body::empty()))
            }),
            start_reference,
            max_connection_age,
            peer_addr: "1.2.3.4:1234".parse().unwrap(),
        };

        let mut req = Request::get("http://example.com")
            .body(Body::empty())
            .unwrap();
        *req.version_mut() = Version::HTTP_2;
        let response = service.call(req).await.unwrap();
        assert_eq!(response.headers().get("Connection"), None);
    }

    #[tokio::test]
    async fn test_max_connection_age_service_http3() {
        tokio::time::pause();

        let start_reference = Instant::now();
        let max_connection_age = Duration::from_secs(0);
        let mut service = MaxConnectionAgeService {
            service: tower::service_fn(|_req: Request<Body>| async {
                Ok::<Response<Body>, hyper::Error>(Response::new(Body::empty()))
            }),
            start_reference,
            max_connection_age,
            peer_addr: "1.2.3.4:1234".parse().unwrap(),
        };

        let mut req = Request::get("http://example.com")
            .body(Body::empty())
            .unwrap();
        *req.version_mut() = Version::HTTP_3;
        let response = service.call(req).await.unwrap();
        assert_eq!(response.headers().get("Connection"), None);
    }

    #[tokio::test]
    async fn test_max_connection_age_service_zero_duration() {
        tokio::time::pause();

        let start_reference = Instant::now();
        let max_connection_age = Duration::from_millis(0);
        let mut service = MaxConnectionAgeService {
            service: tower::service_fn(|_req: Request<Body>| async {
                Ok::<Response<Body>, hyper::Error>(Response::new(Body::empty()))
            }),
            start_reference,
            max_connection_age,
            peer_addr: "1.2.3.4:1234".parse().unwrap(),
        };

        let req = Request::get("http://example.com")
            .body(Body::empty())
            .unwrap();
        let response = service.call(req).await.unwrap();
        assert_eq!(
            response.headers().get("Connection"),
            Some(&HeaderValue::from_static("close"))
        );
    }

    // Note that we unfortunately cannot mock the time in this test because the client calls
    // sleep internally, which advances the clock.  However, this test shouldn't be flakey given
    // the time bounds provided.
    #[tokio::test]
    async fn test_max_connection_age_service_with_hyper_server() {
        // Create a hyper server with the max connection age layer.
        let max_connection_age = Duration::from_secs(1);
        let (_guard, addr) = next_addr();
        let make_svc = make_service_fn(move |conn: &AddrStream| {
            let svc = ServiceBuilder::new()
                .layer(MaxConnectionAgeLayer::new(
                    max_connection_age,
                    0.,
                    conn.remote_addr(),
                ))
                .service(tower::service_fn(|_req: Request<Body>| async {
                    Ok::<Response<Body>, hyper::Error>(Response::new(Body::empty()))
                }));
            futures_util::future::ok::<_, Infallible>(svc)
        });

        tokio::spawn(async move {
            Server::bind(&addr).serve(make_svc).await.unwrap();
        });

        // Wait for the server to start.
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Create a client, which has its own connection pool.
        let client = HttpClient::new(None, &ProxyConfig::default()).unwrap();

        // Responses generated before the client's max connection age has elapsed do not
        // include a `Connection: close` header in the response.
        let req = Request::get(format!("http://{addr}/"))
            .body(Body::empty())
            .unwrap();
        let response = client.send(req).await.unwrap();
        assert_eq!(response.headers().get("Connection"), None);

        let req = Request::get(format!("http://{addr}/"))
            .body(Body::empty())
            .unwrap();
        let response = client.send(req).await.unwrap();
        assert_eq!(response.headers().get("Connection"), None);

        // The first response generated after the client's max connection age has elapsed should
        // include the `Connection: close` header.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let req = Request::get(format!("http://{addr}/"))
            .body(Body::empty())
            .unwrap();
        let response = client.send(req).await.unwrap();
        assert_eq!(
            response.headers().get("Connection"),
            Some(&HeaderValue::from_static("close")),
        );

        // The next request should establish a new connection.
        // Importantly, this also confirms that each connection has its own independent
        // connection age timer.
        let req = Request::get(format!("http://{addr}/"))
            .body(Body::empty())
            .unwrap();
        let response = client.send(req).await.unwrap();
        assert_eq!(response.headers().get("Connection"), None);
    }
}
