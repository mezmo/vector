//! The SSRF guard for the Azure SDK's own `reqwest` client.
//!
//! The client's resolver is a [`GuardedResolver`](crate::ssrf::GuardedResolver), which
//! judges every hostname it dials, the proxy's included. IP literals never reach a
//! resolver, and reqwest exposes no connector hook that can read the destination, so
//! literal destinations and proxies are checked here.

use async_trait::async_trait;
use azure_core::{
    error::ErrorKind,
    http::{AsyncRawResponse, HttpClient, Request, Url},
};
use reqwest_12::redirect::Policy;

use crate::{
    config::ProxyConfig,
    internal_events::SsrfGuardWouldBlock,
    ssrf::{BlockedAddressError, GuardPolicy},
};

/// An Azure SDK transport on top of a guarded `reqwest` client.
#[derive(Debug)]
pub(super) struct GuardedTransport {
    client: reqwest_12::Client,
    policy: GuardPolicy,
    proxy_hosts: ProxyHosts,
}

impl GuardedTransport {
    pub(super) const fn new(
        client: reqwest_12::Client,
        policy: GuardPolicy,
        proxy_hosts: ProxyHosts,
    ) -> Self {
        Self {
            client,
            policy,
            proxy_hosts,
        }
    }

    /// Applies the policy to the destination, then to the proxy for the request's scheme.
    ///
    /// The destination is checked even when the request is proxied, and it goes first, so
    /// when both are blocked the error names it. It also covers a scheme without a proxy,
    /// which reqwest dials directly.
    fn check(&self, request: &Request) -> Result<(), BlockedAddressError> {
        let url = request.url();
        if let Some(host) = url.host_str() {
            self.policy.check_literal(host)?;
        }
        match self.proxy_hosts.for_scheme(url.scheme()) {
            Some(host) => self.policy.check_literal(host),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl HttpClient for GuardedTransport {
    /// Sends `request` unless the guard blocks it.
    ///
    /// The SDK retries every `Io` error, and `reqwest` reports a blocked connection as one.
    /// A blocked request can never succeed, so its error is re-kinded as `Other`, which the
    /// SDK returns at once. Every other error keeps its kind, so transient faults are still
    /// retried.
    async fn execute_request(&self, request: &Request) -> azure_core::Result<AsyncRawResponse> {
        self.check(request)
            .map_err(|blocked| azure_core::Error::new(ErrorKind::Other, blocked))?;

        HttpClient::execute_request(&self.client, request)
            .await
            .map_err(
                |error| match BlockedAddressError::find_in(&error).map(ToString::to_string) {
                    Some(message) => {
                        azure_core::Error::with_error(ErrorKind::Other, error, message)
                    }
                    None => error,
                },
            )
    }
}

/// The hosts of the installed HTTP and HTTPS proxies.
#[derive(Debug, Default)]
pub(super) struct ProxyHosts {
    http: Option<Box<str>>,
    https: Option<Box<str>>,
}

impl ProxyHosts {
    /// The host of the proxy that `reqwest` sends a `scheme` request through.
    ///
    /// `Proxy::http` intercepts only `http` requests and `Proxy::https` only `https`
    /// requests, so any other scheme has no proxy.
    fn for_scheme(&self, scheme: &str) -> Option<&str> {
        match scheme {
            "http" => self.http.as_deref(),
            "https" => self.https.as_deref(),
            _ => None,
        }
    }
}

impl From<&ProxyConfig> for ProxyHosts {
    fn from(proxy: &ProxyConfig) -> Self {
        Self {
            http: proxy.http.as_deref().and_then(proxy_host),
            https: proxy.https.as_deref().and_then(proxy_host),
        }
    }
}

/// The host of `proxy`, read as leniently as `reqwest` reads a proxy URL: a string without
/// a scheme or without a host is read again with `http://` in front.
///
/// Returns `None` only when neither reading has a host. `reqwest` rejects such a proxy, so
/// the client is never built with it.
fn proxy_host(proxy: &str) -> Option<Box<str>> {
    Url::parse(proxy)
        .ok()
        .filter(Url::has_host)
        .or_else(|| Url::parse(&format!("http://{proxy}")).ok())
        .and_then(|url| url.host_str().map(Into::into))
}

/// A redirect policy that follows redirects as `reqwest`'s default does, and reports each
/// one with its target's host, or its whole URL when it has no host.
///
/// Enforce follows no redirects, so every redirect Shadow follows is one Enforce would
/// refuse. Shadow only watches, so it still follows it.
pub(super) fn shadow_redirect_policy() -> Policy {
    let default = Policy::default();
    Policy::custom(move |attempt| {
        let url = attempt.url();
        emit!(SsrfGuardWouldBlock {
            host: url.host_str().unwrap_or(url.as_str()),
        });
        default.redirect(attempt)
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use azure_core::http::Method;

    use super::*;
    use crate::{
        sinks::azure_common::config::build_client_with_resolver,
        ssrf::{GuardMode, GuardedResolver},
        test_util::{
            addr::next_addr,
            ssrf::{
                CountingServer, blocked_total, loopback_is_public, proxy_config, would_block_total,
            },
        },
    };

    /// A transport in `mode` whose proxies are those of `proxy`.
    fn transport(mode: GuardMode, proxy: &ProxyConfig) -> GuardedTransport {
        GuardedTransport::new(
            reqwest_12::Client::new(),
            GuardedResolver::new(mode).policy().clone(),
            ProxyHosts::from(proxy),
        )
    }

    fn request(url: &str) -> Request {
        Request::new(Url::parse(url).unwrap(), Method::Get)
    }

    #[test]
    fn proxy_host_reads_proxy_urls_like_reqwest() {
        let cases = [
            ("http://10.0.0.5:3128", "10.0.0.5"),
            ("10.0.0.5:3128", "10.0.0.5"),
            ("localhost:3128", "localhost"),
            ("[::1]:3128", "[::1]"),
            ("https://user:pw@1.2.3.4", "1.2.3.4"),
            ("socks5://1.2.3.4", "1.2.3.4"),
        ];

        for (proxy, host) in cases {
            assert_eq!(proxy_host(proxy).as_deref(), Some(host), "{proxy}");
        }
    }

    #[test]
    fn proxy_hosts_keeps_each_proxy_for_its_scheme() {
        let proxy = ProxyConfig {
            http: Some("http://10.0.0.5:3128".to_owned()),
            ..ProxyConfig::default()
        };
        let hosts = ProxyHosts::from(&proxy);

        assert_eq!(hosts.for_scheme("http"), Some("10.0.0.5"));
        assert_eq!(hosts.for_scheme("https"), None);
        assert_eq!(hosts.for_scheme("ws"), None);
    }

    #[test]
    fn proxy_check_follows_the_request_scheme() {
        let proxy = ProxyConfig {
            http: Some("http://10.0.0.5:3128".to_owned()),
            ..ProxyConfig::default()
        };
        let transport = transport(GuardMode::Enforce, &proxy);

        transport
            .check(&request("https://public.test/acct"))
            .expect("the http proxy does not carry https requests");
        assert_eq!(
            transport
                .check(&request("http://public.test/acct"))
                .unwrap_err()
                .to_string(),
            "Blocked request to restricted address: 10.0.0.5"
        );
    }

    #[test]
    fn proxy_shared_by_both_schemes_is_checked_once_per_request() {
        vector_lib::metrics::init_test();
        let proxy = proxy_config("http://10.0.0.5:3128");

        transport(GuardMode::Shadow, &proxy)
            .check(&request("https://public.test/acct"))
            .unwrap();
        assert_eq!(would_block_total(), 1.0);

        transport(GuardMode::Enforce, &proxy)
            .check(&request("https://public.test/acct"))
            .unwrap_err();
        assert_eq!(blocked_total(), 1.0);
    }

    #[tokio::test]
    async fn blocked_connection_is_not_retried_by_the_sdk() {
        let server = CountingServer::spawn().await;
        let client = build_client_with_resolver(
            format!("BlobEndpoint=http://localhost:{}/acct", server.port()),
            "logs".to_owned(),
            &ProxyConfig::default(),
            GuardedResolver::new(GuardMode::Enforce),
        )
        .unwrap();

        let error = client
            .get_properties(None)
            .await
            .expect_err("localhost resolves only to loopback");

        // The SDK wraps the error in its own message, so the blocked host is read from the
        // chain rather than from `to_string()`.
        assert_eq!(error.kind(), &ErrorKind::Other);
        assert_eq!(
            BlockedAddressError::find_in(&error).unwrap().to_string(),
            "Blocked request to restricted address: localhost"
        );
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn transport_keeps_the_kind_of_other_errors() {
        let (_guard, addr) = next_addr();
        let policy = GuardedResolver::new(GuardMode::Enforce)
            .with_predicate(loopback_is_public)
            .policy()
            .clone();
        // A system proxy from the environment would answer the dial with a 502, which is
        // not an error.
        let client = reqwest_12::ClientBuilder::new().no_proxy().build().unwrap();
        let transport = GuardedTransport::new(client, policy, ProxyHosts::default());
        let request = Request::new(Url::parse(&format!("http://{addr}/")).unwrap(), Method::Get);

        let error = transport
            .execute_request(&request)
            .await
            .expect_err("nothing listens on the reserved port");

        assert_eq!(error.kind(), &ErrorKind::Io);
        assert!(BlockedAddressError::find_in(&error).is_none());
    }
}
