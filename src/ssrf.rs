//! SSRF guard for HTTP clients that dial user-supplied endpoints.
//!
//! The endpoint of a component such as the `http_client` source is attacker-controlled:
//! a tenant can point it at any hostname. Validating that hostname when the config is
//! saved is not enough, because DNS is re-resolved on every connection and the answer
//! can change between the check and the dial (DNS rebinding). A check that is not bound
//! to the connection is advisory.
//!
//! This module moves the check to the point where a connection is actually made, so what
//! gets validated is what gets connected to. hyper's `HttpConnector` only consults the
//! resolver for hostnames and dials an IP literal directly, so the guard has two halves:
//! [`GuardedResolver`] checks every address a hostname resolves to, and
//! [`GuardedConnector`] checks IP-literal targets before dialing. Both see every
//! connection the client opens, including the one to a proxy.

use std::{
    error::Error,
    ffi::OsString,
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, OnceLock},
    task::{Context, Poll},
};

use futures::{FutureExt, TryFutureExt, future::BoxFuture};
use http::Uri;
use hyper::client::{
    HttpConnector,
    connect::dns::{GaiResolver, Name},
};
use tokio::net::TcpStream;
use tower::Service;

use crate::internal_events::{SsrfGuardBlocked, SsrfGuardWouldBlock};

/// Marks a local-deploy agent, which runs inside the customer's own network.
const LOCAL_DEPLOY_ENV: &str = "MEZMO_LOCAL_DEPLOY_AUTH_TOKEN";

type BlockedPredicate = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;
type BoxError = Box<dyn Error + Send + Sync>;

/// How a guarded client treats a destination in a restricted range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GuardMode {
    /// Reject the connection.
    #[default]
    Enforce,
    /// Skip the checks.
    Off,
    /// Allow the connection and report that it would have been rejected.
    Shadow,
}

/// Returns `requested`, or [`GuardMode::Off`] on a local-deploy agent.
///
/// A local-deploy agent runs in the customer's network, where internal destinations and
/// proxies on private addresses are the customer's own and legitimate.
pub fn process_mode(requested: GuardMode) -> GuardMode {
    effective_mode(is_local_deploy(), requested)
}

const fn effective_mode(local_deploy: bool, requested: GuardMode) -> GuardMode {
    if local_deploy {
        GuardMode::Off
    } else {
        requested
    }
}

#[cfg(any(
    feature = "sinks-azure_blob",
    feature = "sinks-clickhouse",
    feature = "sinks-elasticsearch",
    feature = "sinks-http",
    feature = "sinks-loki",
    feature = "sinks-mezmo_opentelemetry",
    feature = "sinks-prometheus",
    feature = "sinks-splunk_hec",
    feature = "sinks-sumo_logic",
))]
pub(crate) use user_sink::user_sink_guard_mode_from_env;

/// Looks up an environment variable by name.
type EnvLookup = fn(&str) -> Option<OsString>;

fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// Read once. The first call on a local-deploy agent logs that the guard is disabled.
fn is_local_deploy() -> bool {
    static LOCAL_DEPLOY: OnceLock<bool> = OnceLock::new();

    *LOCAL_DEPLOY.get_or_init(|| {
        let local_deploy = read_local_deploy(process_env);
        if local_deploy {
            info!(message = "SSRF guard is disabled for local deploy.");
        }
        local_deploy
    })
}

fn read_local_deploy(env: EnvLookup) -> bool {
    // Presence alone marks a local deploy. The value is a credential, so it is never
    // inspected or logged.
    env(LOCAL_DEPLOY_ENV).is_some()
}

/// The guard mode of user-facing sinks that accept an endpoint URL.
#[cfg(any(
    feature = "sinks-azure_blob",
    feature = "sinks-clickhouse",
    feature = "sinks-elasticsearch",
    feature = "sinks-http",
    feature = "sinks-loki",
    feature = "sinks-mezmo_opentelemetry",
    feature = "sinks-prometheus",
    feature = "sinks-splunk_hec",
    feature = "sinks-sumo_logic",
))]
mod user_sink {
    use std::{ffi::OsStr, sync::OnceLock};

    use super::{EnvLookup, GuardMode, process_env, read_local_deploy};

    /// Deployment switch that lets user-facing sinks reach internal destinations.
    const ALLOW_INTERNAL_DESTINATIONS_ENV: &str = "MEZMO_SSRF_GUARD_ALLOW_INTERNAL_DESTINATIONS";

    /// The mode a user-facing sink that has not opted out of the guard requests.
    ///
    /// The deployment switch selects [`GuardMode::Shadow`], and its absence selects
    /// [`GuardMode::Enforce`], so the default is the safe one. The client applies
    /// [`super::process_mode`] on top.
    const fn user_sink_guard_mode(allow_internal_env: bool) -> GuardMode {
        if allow_internal_env {
            GuardMode::Shadow
        } else {
            GuardMode::Enforce
        }
    }

    /// [`user_sink_guard_mode`] for this process.
    pub(crate) fn user_sink_guard_mode_from_env() -> GuardMode {
        user_sink_guard_mode(allows_internal_destinations())
    }

    /// Read once. The first call logs when the switch puts the guard in shadow mode.
    fn allows_internal_destinations() -> bool {
        static ALLOW_INTERNAL: OnceLock<bool> = OnceLock::new();

        *ALLOW_INTERNAL.get_or_init(|| {
            if announces_shadow_mode(process_env) {
                info!(
                    message = "SSRF guard runs in shadow mode for user-facing sinks.",
                    env = ALLOW_INTERNAL_DESTINATIONS_ENV,
                );
            }
            read_allow_internal(process_env)
        })
    }

    /// Whether the switch puts the guard in shadow mode. On a local-deploy agent
    /// [`super::process_mode`] turns the guard off whatever the switch says, and
    /// [`super::is_local_deploy`] logs that instead.
    fn announces_shadow_mode(env: EnvLookup) -> bool {
        read_allow_internal(env) && !read_local_deploy(env)
    }

    fn read_allow_internal(env: EnvLookup) -> bool {
        is_true(
            env(ALLOW_INTERNAL_DESTINATIONS_ENV)
                .as_deref()
                .and_then(OsStr::to_str),
        )
    }

    fn is_true(value: Option<&str>) -> bool {
        value.is_some_and(|value| value.eq_ignore_ascii_case("true"))
    }

    #[cfg(test)]
    mod tests {
        use std::ffi::OsString;

        use super::*;
        use crate::ssrf::effective_mode;

        /// The mode a user-facing sink's client runs in, from `env` instead of the process.
        fn user_sink_mode_in(env: EnvLookup) -> GuardMode {
            effective_mode(
                read_local_deploy(env),
                user_sink_guard_mode(read_allow_internal(env)),
            )
        }

        #[test]
        fn user_sink_mode_follows_the_switch() {
            assert_eq!(user_sink_guard_mode(false), GuardMode::Enforce);
            assert_eq!(user_sink_guard_mode(true), GuardMode::Shadow);
        }

        #[test]
        fn user_sink_mode_with_no_env_enforces() {
            let env: EnvLookup = |_| None;

            assert_eq!(user_sink_mode_in(env), GuardMode::Enforce);
        }

        #[test]
        fn allow_internal_switch_puts_user_sinks_in_shadow() {
            let env: EnvLookup = |name| {
                (name == "MEZMO_SSRF_GUARD_ALLOW_INTERNAL_DESTINATIONS").then(|| "TRUE".into())
            };

            assert_eq!(user_sink_mode_in(env), GuardMode::Shadow);
        }

        #[test]
        fn allow_internal_switch_other_values_enforce() {
            let env: EnvLookup =
                |name| (name == "MEZMO_SSRF_GUARD_ALLOW_INTERNAL_DESTINATIONS").then(|| "1".into());

            assert_eq!(user_sink_mode_in(env), GuardMode::Enforce);
        }

        #[test]
        fn local_deploy_token_turns_user_sink_guard_off() {
            // Presence is enough, whatever the value.
            let env: EnvLookup =
                |name| (name == "MEZMO_LOCAL_DEPLOY_AUTH_TOKEN").then(OsString::new);
            let with_switch: EnvLookup = |name| match name {
                "MEZMO_LOCAL_DEPLOY_AUTH_TOKEN" => Some("token".into()),
                "MEZMO_SSRF_GUARD_ALLOW_INTERNAL_DESTINATIONS" => Some("true".into()),
                _ => None,
            };

            for env in [env, with_switch] {
                assert_eq!(user_sink_mode_in(env), GuardMode::Off);
            }
        }

        #[test]
        fn shadow_mode_is_announced_only_off_local_deploy() {
            let none: EnvLookup = |_| None;
            let switch: EnvLookup = |name| {
                (name == "MEZMO_SSRF_GUARD_ALLOW_INTERNAL_DESTINATIONS").then(|| "true".into())
            };
            let local_deploy_with_switch: EnvLookup = |name| match name {
                "MEZMO_LOCAL_DEPLOY_AUTH_TOKEN" => Some("token".into()),
                "MEZMO_SSRF_GUARD_ALLOW_INTERNAL_DESTINATIONS" => Some("true".into()),
                _ => None,
            };

            assert!(!announces_shadow_mode(none));
            assert!(announces_shadow_mode(switch));
            assert!(!announces_shadow_mode(local_deploy_with_switch));
        }

        #[test]
        fn switch_is_on_only_for_true() {
            assert!(is_true(Some("true")));
            assert!(is_true(Some("TRUE")));
            assert!(is_true(Some("True")));
            assert!(!is_true(None));
            assert!(!is_true(Some("")));
            assert!(!is_true(Some("1")));
            assert!(!is_true(Some("yes")));
            assert!(!is_true(Some(" true")));
        }
    }
}

/// A connection refused because its target is in a restricted range.
#[derive(Debug)]
pub struct BlockedAddressError {
    host: String,
}

impl BlockedAddressError {
    fn new(host: &str) -> Self {
        Self {
            host: host.to_owned(),
        }
    }

    /// The host as it appeared in the URI, or the name that was resolved.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Finds a `BlockedAddressError` anywhere in the chain of `error`.
    ///
    /// The search steps into the payload of every `io::Error` it passes, because
    /// `io::Error::source()` skips its own payload, and hyper-proxy wraps every connector
    /// error in an `io::Error`.
    pub fn find_in<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a Self> {
        let mut node = Some(error);
        while let Some(error) = node {
            if let Some(blocked) = error.downcast_ref::<Self>() {
                return Some(blocked);
            }
            node = match error
                .downcast_ref::<io::Error>()
                .and_then(io::Error::get_ref)
            {
                Some(payload) => Some(payload as &(dyn Error + 'static)),
                None => error.source(),
            };
        }
        None
    }
}

impl fmt::Display for BlockedAddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Blocked request to restricted address: {}", self.host)
    }
}

impl Error for BlockedAddressError {}

/// The mode and the restricted-range predicate shared by every layer of one client.
#[derive(Clone)]
pub(crate) struct GuardPolicy {
    blocked: BlockedPredicate,
    mode: GuardMode,
}

impl GuardPolicy {
    fn new(mode: GuardMode) -> Self {
        Self {
            blocked: Arc::new(is_blocked),
            mode,
        }
    }

    pub(crate) const fn mode(&self) -> GuardMode {
        self.mode
    }

    /// Whether `host` is an IP literal in a restricted range, whatever the mode.
    ///
    /// The literal is parsed the way hyper parses it before dialing: brackets trimmed,
    /// then IPv4 or IPv6. Anything else is a name and is left to the resolver.
    fn is_blocked_literal(&self, host: &str) -> bool {
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|addr| (self.blocked)(addr))
    }

    /// Applies the mode to `host` if it is an IP literal in a restricted range: Enforce
    /// rejects it and Shadow reports it.
    pub(crate) fn check_literal(&self, host: &str) -> Result<(), BlockedAddressError> {
        if self.mode == GuardMode::Off || !self.is_blocked_literal(host) {
            return Ok(());
        }
        self.reject(host)
    }

    /// Returns the addresses a connection to `host` may use.
    ///
    /// Enforce drops restricted addresses and fails when none are left. Shadow keeps every
    /// address, and reports when enforcing would have failed.
    fn check_resolved(
        &self,
        mut addrs: Vec<SocketAddr>,
        host: &str,
    ) -> Result<Vec<SocketAddr>, BlockedAddressError> {
        if self.mode == GuardMode::Off {
            return Ok(addrs);
        }

        let blocked: Vec<IpAddr> = addrs
            .iter()
            .map(SocketAddr::ip)
            .filter(|addr| (self.blocked)(*addr))
            .collect();

        if blocked.is_empty() {
            return Ok(addrs);
        }
        if blocked.len() == addrs.len() {
            return self.reject(host).map(|()| addrs);
        }
        if self.mode == GuardMode::Shadow {
            return Ok(addrs);
        }

        warn!(
            message = "Dropped resolved addresses in a restricted range for a user-supplied endpoint.",
            host = %host,
            blocked = ?blocked,
            internal_log_rate_limit = true,
        );
        addrs.retain(|addr| !(self.blocked)(addr.ip()));
        Ok(addrs)
    }

    fn reject(&self, host: &str) -> Result<(), BlockedAddressError> {
        match self.mode {
            GuardMode::Enforce => {
                emit!(SsrfGuardBlocked { host });
                Err(BlockedAddressError::new(host))
            }
            GuardMode::Shadow => {
                emit!(SsrfGuardWouldBlock { host });
                Ok(())
            }
            GuardMode::Off => Ok(()),
        }
    }
}

impl fmt::Debug for GuardPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuardPolicy")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

/// Resolves hostnames for a client and checks every address it returns against the
/// client's [`GuardMode`].
///
/// Guarded and unguarded clients share this one type, so `HttpClient` has a single
/// concrete connector type whatever the mode.
#[derive(Clone, Debug)]
pub struct GuardedResolver {
    policy: GuardPolicy,
    resolve: Lookup,
}

impl GuardedResolver {
    /// Creates a resolver on top of the system resolver.
    pub fn new(mode: GuardMode) -> Self {
        Self {
            policy: GuardPolicy::new(mode),
            resolve: Lookup::system(),
        }
    }

    pub(crate) const fn policy(&self) -> &GuardPolicy {
        &self.policy
    }
}

#[cfg(test)]
impl GuardedResolver {
    /// Replaces the restricted-range predicate. Tests use it to treat loopback as public,
    /// since CI cannot dial a real public address.
    pub(crate) fn with_predicate(
        mut self,
        blocked: impl Fn(IpAddr) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.policy.blocked = Arc::new(blocked);
        self
    }

    /// Replaces the system resolver.
    pub(crate) fn with_resolve(
        mut self,
        resolve: impl Fn(Name) -> BoxFuture<'static, io::Result<Vec<SocketAddr>>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.resolve = Lookup(Arc::new(resolve));
        self
    }
}

/// Looks a name up. Production always uses the system resolver.
#[derive(Clone)]
struct Lookup(Arc<dyn Fn(Name) -> BoxFuture<'static, io::Result<Vec<SocketAddr>>> + Send + Sync>);

impl Lookup {
    fn system() -> Self {
        let gai = GaiResolver::new();
        Self(Arc::new(move |name| {
            // `GaiResolver` is always ready, so calling a fresh clone skips `poll_ready`.
            gai.clone().call(name).map_ok(Iterator::collect).boxed()
        }))
    }
}

impl fmt::Debug for Lookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Lookup")
    }
}

impl Service<Name> for GuardedResolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let policy = self.policy.clone();
        let host = name.as_str().to_owned();
        let lookup = (self.resolve.0)(name);

        async move {
            let addrs = lookup.await?;
            Ok(policy.check_resolved(addrs, &host)?.into_iter())
        }
        .boxed()
    }
}

/// Lets a `reqwest` 0.12 client resolve through the guard.
impl reqwest_12::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest_12::dns::Name) -> reqwest_12::dns::Resolving {
        let mut resolver = self.clone();
        let name = name.as_str().parse::<Name>();

        Box::pin(async move {
            let addrs = resolver.call(name?).await?;
            Ok(Box::new(addrs) as reqwest_12::dns::Addrs)
        })
    }
}

/// The TCP connector every `HttpClient` is built on.
///
/// Hostnames go through [`GuardedResolver`]. IP-literal targets never reach a resolver, so
/// they are checked here before dialing. A proxy is just another target to this
/// connector, which is what guards the connection to a proxy.
#[derive(Clone, Debug)]
pub struct GuardedConnector {
    inner: HttpConnector<GuardedResolver>,
    policy: GuardPolicy,
}

#[cfg(test)]
impl GuardedConnector {
    /// Creates a connector on top of the system resolver.
    pub(crate) fn new(mode: GuardMode) -> Self {
        Self::from(GuardedResolver::new(mode))
    }
}

impl From<GuardedResolver> for GuardedConnector {
    fn from(resolver: GuardedResolver) -> Self {
        let policy = resolver.policy().clone();
        let mut inner = HttpConnector::new_with_resolver(resolver);
        // TLS is layered on top by `HttpsConnector`, so `https` targets are expected.
        inner.enforce_http(false);
        Self { inner, policy }
    }
}

impl Service<Uri> for GuardedConnector {
    type Response = TcpStream;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        if let Some(host) = dst.host()
            && let Err(error) = self.policy.check_literal(host)
        {
            return futures::future::ready(Err(error.into())).boxed();
        }
        self.inner.call(dst).map_err(Into::into).boxed()
    }
}

/// Returns `true` if `addr` is in a range a user-supplied endpoint must never reach:
/// loopback, link-local (the cloud metadata service lives at `169.254.169.254`), private
/// networks, and the various reserved or special-purpose blocks.
///
/// This set is fixed by RFC. It is deliberately not configurable.
pub fn is_blocked(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(addr) => is_blocked_v4(addr),
        IpAddr::V6(addr) => is_blocked_v6(addr),
    }
}

fn is_blocked_v4(addr: Ipv4Addr) -> bool {
    let [a, b, c, _] = addr.octets();
    match a {
        // "This network" (RFC 1122)
        0 => true,
        // Private (RFC 1918)
        10 => true,
        // Shared address space / CGNAT (RFC 6598)
        100 => (64..=127).contains(&b),
        // Loopback (RFC 1122)
        127 => true,
        // Link-local, which includes the cloud metadata service (RFC 3927)
        169 => b == 254,
        // Private (RFC 1918)
        172 => (16..=31).contains(&b),
        192 => match (b, c) {
            // IETF protocol assignments (RFC 6890)
            (0, 0) => true,
            // TEST-NET-1 (RFC 5737)
            (0, 2) => true,
            // 6to4 relay anycast (RFC 3068)
            (88, 99) => true,
            // Private (RFC 1918)
            (168, _) => true,
            _ => false,
        },
        198 => match (b, c) {
            // Benchmarking (RFC 2544)
            (18 | 19, _) => true,
            // TEST-NET-2 (RFC 5737)
            (51, 100) => true,
            _ => false,
        },
        // TEST-NET-3 (RFC 5737)
        203 => b == 0 && c == 113,
        // Multicast (RFC 5771). Also covers 233.252.0.0/24 (MCAST-TEST-NET).
        224..=239 => true,
        // Reserved (RFC 1112), including the broadcast address
        240..=255 => true,
        _ => false,
    }
}

fn is_blocked_v6(addr: Ipv6Addr) -> bool {
    // These must be judged before unwrapping to IPv4: `::1` and `::` are themselves
    // IPv4-compatible addresses and would otherwise unwrap to 0.0.0.1 and 0.0.0.0.
    if addr.is_loopback() || addr.is_unspecified() || addr.is_multicast() {
        return true;
    }

    // IPv4-mapped (`::ffff:a.b.c.d`) and the deprecated IPv4-compatible (`::a.b.c.d`)
    // forms both reach an IPv4 destination, so they are judged as IPv4. Without this,
    // `::ffff:169.254.169.254` walks straight past the v6 checks.
    if let Some(v4) = addr.to_ipv4() {
        return is_blocked_v4(v4);
    }

    let segments = addr.segments();

    // 64:ff9b::/32 outside the well-known /96, which includes the NAT64 local-use prefix
    // 64:ff9b:1::/48 (RFC 8215). The operator chooses how its translator maps these
    // addresses, so the IPv4 destination cannot be decoded and they are blocked. The
    // well-known /96 has a fixed mapping and is judged by its embedded IPv4 address.
    if segments[..2] == [0x0064, 0xff9b] && segments[2..6] != [0, 0, 0, 0] {
        return true;
    }

    if let Some(v4) = embedded_v4(segments) {
        return is_blocked_v4(v4);
    }

    let octets = addr.octets();

    // Unique local (RFC 4193)
    (octets[0] & 0xfe) == 0xfc
        // Link-local unicast (RFC 4291)
        || (octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80)
        // Site-local (RFC 3513). Deprecated by RFC 3879, but a deprecated prefix is
        // still a routable one: hosts and routers that predate the deprecation still
        // answer on it, so it stays reachable from the worker and must be rejected.
        || (octets[0] == 0xfe && (octets[1] & 0xc0) == 0xc0)
        // Teredo (RFC 4380). The destination is an IPv4 relay and an obfuscated IPv4
        // client, reached through tunneling rather than at the address itself.
        || (segments[0] == 0x2001 && segments[1] == 0)
        // Documentation (RFC 3849)
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        // Discard-only (RFC 6666)
        || (segments[0] == 0x0100 && segments[1..4] == [0, 0, 0])
}

/// The IPv4 destination of an address form that translates or tunnels to IPv4.
fn embedded_v4(segments: [u16; 8]) -> Option<Ipv4Addr> {
    let v4 = |high: u16, low: u16| Ipv4Addr::from((u32::from(high) << 16) | u32::from(low));
    match segments {
        // NAT64 well-known prefix (RFC 6052)
        [0x0064, 0xff9b, 0, 0, 0, 0, high, low] => Some(v4(high, low)),
        // SIIT IPv4-translated (RFC 2765): `::ffff:0:a.b.c.d`
        [0, 0, 0, 0, 0xffff, 0, high, low] => Some(v4(high, low)),
        // 6to4 (RFC 3056) carries the IPv4 address in bits 16-47
        [0x2002, high, low, ..] => Some(v4(high, low)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::{collections::VecDeque, sync::Mutex, time::Duration};

    use tokio::net::TcpListener;

    use super::*;
    use crate::test_util::ssrf::{blocked_total, would_block_total};

    fn name(name: &str) -> Name {
        name.parse().expect("valid name")
    }

    fn socket(addr: &str) -> SocketAddr {
        SocketAddr::new(addr.parse().expect("valid address"), 80)
    }

    /// A fake lookup that returns each answer in turn.
    fn answers<const N: usize>(
        answers: [Vec<SocketAddr>; N],
    ) -> impl Fn(Name) -> BoxFuture<'static, io::Result<Vec<SocketAddr>>> + Send + Sync + 'static
    {
        let answers = Mutex::new(VecDeque::from(answers));
        move |_name| {
            let answer = answers
                .lock()
                .unwrap()
                .pop_front()
                .expect("an answer per lookup");
            futures::future::ready(Ok(answer)).boxed()
        }
    }

    fn blocked(addr: &str) -> bool {
        is_blocked(addr.parse::<IpAddr>().expect("valid address"))
    }

    #[test]
    fn blocks_cloud_metadata() {
        // The address the VM-713 report read IAM credentials from.
        assert!(blocked("169.254.169.254"));
        assert!(blocked("169.254.0.1"));
    }

    #[test]
    fn blocks_loopback() {
        // The Vector GraphQL control-plane leg of the same report.
        assert!(blocked("127.0.0.1"));
        assert!(blocked("127.1.2.3"));
        assert!(blocked("::1"));
    }

    #[test]
    fn blocks_private_ranges() {
        assert!(blocked("10.0.0.1"));
        assert!(blocked("172.16.0.1"));
        assert!(blocked("172.31.255.255"));
        assert!(blocked("192.168.1.1"));
        assert!(blocked("100.64.0.1"));
    }

    #[test]
    fn allows_public_addresses() {
        assert!(!blocked("1.1.1.1"));
        assert!(!blocked("8.8.8.8"));
        assert!(!blocked("93.184.216.34"));
        // Adjacent to private ranges but outside them.
        assert!(!blocked("172.15.255.255"));
        assert!(!blocked("172.32.0.0"));
        assert!(!blocked("100.63.255.255"));
        assert!(!blocked("100.128.0.0"));
        assert!(!blocked("169.253.255.255"));
        assert!(!blocked("2606:4700:4700::1111"));
        assert!(!blocked("2001:4860:4860::8888"));
        assert!(!blocked("2001:4860:4860::8844"));
    }

    #[test]
    fn blocks_ipv4_mapped_and_compatible_forms() {
        // An IPv4-mapped address reaches the same host, so it must be judged as IPv4.
        assert!(blocked("::ffff:169.254.169.254"));
        assert!(blocked("::ffff:127.0.0.1"));
        assert!(blocked("::ffff:10.0.0.1"));
        assert!(!blocked("::ffff:1.1.1.1"));
    }

    #[test]
    fn blocks_nat64_embedded_targets() {
        // 64:ff9b::169.254.169.254
        assert!(blocked("64:ff9b::a9fe:a9fe"));
        // 64:ff9b::127.0.0.1
        assert!(blocked("64:ff9b::7f00:1"));
        // 64:ff9b::1.1.1.1 embeds a public target.
        assert!(!blocked("64:ff9b::101:101"));
    }

    #[test]
    fn blocks_nat64_prefix_outside_the_well_known_96() {
        // 64:ff9b::/32 outside 64:ff9b::/96 is blocked whatever it embeds, including the
        // local-use 64:ff9b:1::/48.
        assert!(blocked("64:ff9b:1::1"));
        assert!(blocked("64:ff9b:1::101:101"));
        assert!(blocked("64:ff9b:1:ffff:ffff:ffff:ffff:ffff"));
        assert!(blocked("64:ff9b:2::101:101"));
        assert!(blocked("64:ff9b:0:0:1::101:101"));
        assert!(blocked("64:ff9b:ffff:ffff:ffff:ffff:ffff:ffff"));
        // Just outside the /32.
        assert!(!blocked("64:ff9c::101:101"));
        assert!(!blocked("64:ff9a:ffff:ffff:ffff:ffff:ffff:ffff"));
    }

    #[test]
    fn blocks_teredo() {
        assert!(blocked("2001::1"));
        // RFC 4380 example: server 65.54.227.120, client 192.0.2.45.
        assert!(blocked("2001:0:4136:e378:8000:63bf:3fff:fdd2"));
        assert!(blocked("2001:0:ffff:ffff:ffff:ffff:ffff:ffff"));
        // Just outside 2001::/32.
        assert!(!blocked("2001:1::1"));
    }

    #[test]
    fn blocks_6to4_embedded_targets() {
        // 2002:a9fe:a9fe:: embeds 169.254.169.254.
        assert!(blocked("2002:a9fe:a9fe::1"));
        // 2002:7f00:1:: embeds 127.0.0.1.
        assert!(blocked("2002:7f00:1::"));
        // 2002:a00:5:: embeds 10.0.0.5.
        assert!(blocked("2002:a00:5:1::1"));
        // 2002:101:101:: embeds the public 1.1.1.1.
        assert!(!blocked("2002:101:101::1"));
    }

    #[test]
    fn blocks_siit_translated_targets() {
        assert!(blocked("::ffff:0:169.254.169.254"));
        assert!(blocked("::ffff:0:127.0.0.1"));
        assert!(blocked("::ffff:0:10.0.0.5"));
        assert!(!blocked("::ffff:0:1.1.1.1"));
    }

    #[test]
    fn blocks_ipv6_internal_ranges() {
        assert!(blocked("::"));
        assert!(blocked("fc00::1"));
        assert!(blocked("fd12:3456::1"));
        assert!(blocked("fe80::1"));
        assert!(blocked("febf:ffff::1"));
        // Site-local (fec0::/10): deprecated, still routable.
        assert!(blocked("fec0::1"));
        assert!(blocked("feff:ffff::1"));
        assert!(blocked("ff02::1"));
        assert!(blocked("2001:db8::1"));
        assert!(blocked("100::1"));
    }

    #[test]
    fn blocks_reserved_and_special_ranges() {
        assert!(blocked("0.0.0.0"));
        assert!(blocked("0.1.2.3"));
        assert!(blocked("192.0.0.1"));
        assert!(blocked("192.0.2.1"));
        assert!(blocked("192.88.99.1"));
        assert!(blocked("198.18.0.1"));
        assert!(blocked("198.19.255.255"));
        assert!(blocked("198.51.100.1"));
        assert!(blocked("203.0.113.1"));
        assert!(blocked("224.0.0.1"));
        assert!(blocked("233.252.0.1"));
        assert!(blocked("240.0.0.1"));
        assert!(blocked("255.255.255.255"));
    }

    #[tokio::test]
    async fn resolver_rejects_internal_only_name() {
        let mut resolver = GuardedResolver::new(GuardMode::Enforce);

        let error = resolver
            .call(name("localhost"))
            .await
            .expect_err("localhost resolves only to loopback and must be rejected");

        let blocked = error
            .downcast_ref::<BlockedAddressError>()
            .expect("the resolver returns the policy error itself");
        assert_eq!(blocked.host(), "localhost");
    }

    #[tokio::test]
    async fn disabled_resolver_permits_internal_name() {
        let mut resolver = GuardedResolver::new(GuardMode::Off);

        let addrs = resolver
            .call(name("localhost"))
            .await
            .expect("guard is disabled, so loopback must resolve");

        assert!(addrs.count() > 0);
    }

    #[tokio::test]
    async fn resolver_permits_public_address() {
        let mut resolver = GuardedResolver::new(GuardMode::Enforce)
            .with_resolve(answers([vec![socket("1.1.1.1")]]));

        let addrs: Vec<_> = resolver.call(name("public.test")).await.unwrap().collect();

        assert_eq!(addrs, [socket("1.1.1.1")]);
    }

    #[tokio::test]
    async fn resolver_rechecks_every_lookup() {
        // A rebinding name answers with a public address for the check, then an internal
        // one for the connection. Each lookup is judged on its own answer.
        let mut resolver = GuardedResolver::new(GuardMode::Enforce).with_resolve(answers([
            vec![socket("1.1.1.1")],
            vec![socket("127.0.0.1")],
        ]));

        assert!(resolver.call(name("rebind.test")).await.is_ok());
        let error = resolver
            .call(name("rebind.test"))
            .await
            .expect_err("the second answer is loopback");

        assert_eq!(
            error.downcast_ref::<BlockedAddressError>().unwrap().host(),
            "rebind.test"
        );
    }

    #[tokio::test]
    async fn resolver_drops_restricted_addresses_from_a_mixed_answer() {
        let mut resolver = GuardedResolver::new(GuardMode::Enforce)
            .with_resolve(answers([vec![socket("10.0.0.1"), socket("1.1.1.1")]]));

        let addrs: Vec<_> = resolver.call(name("mixed.test")).await.unwrap().collect();

        assert_eq!(addrs, [socket("1.1.1.1")]);
    }

    #[tokio::test]
    async fn shadow_resolver_returns_every_address() {
        let answer = vec![socket("10.0.0.1"), socket("127.0.0.1")];
        let mut resolver =
            GuardedResolver::new(GuardMode::Shadow).with_resolve(answers([answer.clone()]));

        let addrs: Vec<_> = resolver
            .call(name("internal.test"))
            .await
            .unwrap()
            .collect();

        assert_eq!(addrs, answer);
    }

    #[tokio::test]
    async fn resolver_uses_the_injected_predicate() {
        let mut resolver = GuardedResolver::new(GuardMode::Enforce)
            .with_predicate(|addr| addr.is_loopback())
            .with_resolve(answers([
                vec![socket("10.0.0.1")],
                vec![socket("127.0.0.1")],
            ]));

        assert!(resolver.call(name("private.test")).await.is_ok());
        assert!(resolver.call(name("loopback.test")).await.is_err());
    }

    #[tokio::test]
    async fn reqwest_resolver_rejects_internal_only_name() {
        let resolver = GuardedResolver::new(GuardMode::Enforce);

        let error = reqwest_12::dns::Resolve::resolve(&resolver, "localhost".parse().unwrap())
            .await
            .err()
            .expect("localhost resolves only to loopback and must be rejected");

        let blocked = error
            .downcast_ref::<BlockedAddressError>()
            .expect("the resolver returns the policy error itself");
        assert_eq!(blocked.host(), "localhost");
    }

    #[tokio::test]
    async fn disabled_reqwest_resolver_permits_internal_name() {
        let resolver = GuardedResolver::new(GuardMode::Off);

        let addrs = reqwest_12::dns::Resolve::resolve(&resolver, "localhost".parse().unwrap())
            .await
            .unwrap_or_else(|error| panic!("guard is disabled, so loopback must resolve: {error}"));

        assert!(addrs.count() > 0);
    }

    #[test]
    fn default_mode_enforces() {
        assert_eq!(GuardMode::default(), GuardMode::Enforce);
    }

    #[tokio::test]
    async fn connector_rejects_restricted_literals_before_dialing() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut connector = GuardedConnector::new(GuardMode::Enforce);

        for host in [
            "127.0.0.1",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "0.0.0.0",
            "10.0.0.5",
        ] {
            let uri: Uri = format!("http://{host}:{port}/").parse().unwrap();
            let error = connector
                .call(uri)
                .await
                .expect_err("a restricted literal must be rejected");

            assert_eq!(
                error.downcast_ref::<BlockedAddressError>().unwrap().host(),
                host
            );
        }

        // Nothing was dialed, so nothing is waiting to be accepted.
        let accepted = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
        assert!(accepted.is_err(), "the connector dialed a blocked literal");
    }

    #[tokio::test]
    async fn enforce_counts_each_blocked_connection() {
        vector_lib::metrics::init_test();
        let mut connector = GuardedConnector::new(GuardMode::Enforce);
        let mut resolver = GuardedResolver::new(GuardMode::Enforce).with_resolve(answers([
            vec![socket("10.0.0.1")],
            vec![socket("10.0.0.1"), socket("1.1.1.1")],
        ]));

        let uri: Uri = "http://127.0.0.1:1/".parse().unwrap();
        assert!(connector.call(uri).await.is_err());
        assert!(resolver.call(name("internal.test")).await.is_err());
        // A mixed answer keeps its public address, so the connection is not blocked.
        assert!(resolver.call(name("mixed.test")).await.is_ok());

        assert_eq!(blocked_total(), 2.0);
        assert_eq!(would_block_total(), 0.0);
    }

    #[tokio::test]
    async fn shadow_and_off_connectors_dial_restricted_literals() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri: Uri = format!("http://{}/", listener.local_addr().unwrap())
            .parse()
            .unwrap();

        for mode in [GuardMode::Shadow, GuardMode::Off] {
            GuardedConnector::new(mode)
                .call(uri.clone())
                .await
                .unwrap_or_else(|error| panic!("{mode:?} must dial: {error}"));
            listener.accept().await.unwrap();
        }
    }

    #[test]
    fn literal_check_matches_hyper_parsing() {
        let policy = GuardPolicy::new(GuardMode::Enforce);

        assert!(policy.is_blocked_literal("127.0.0.1"));
        assert!(policy.is_blocked_literal("[::1]"));
        assert!(policy.is_blocked_literal("[::ffff:169.254.169.254]"));
        assert!(!policy.is_blocked_literal("1.1.1.1"));
        // Not a literal to hyper or to the standard library: the resolver judges these.
        assert!(!policy.is_blocked_literal("127.1"));
        assert!(!policy.is_blocked_literal("2130706433"));
        assert!(!policy.is_blocked_literal("localhost"));
    }

    #[test]
    fn effective_mode_is_off_for_local_deploy() {
        for mode in [GuardMode::Enforce, GuardMode::Off, GuardMode::Shadow] {
            assert_eq!(effective_mode(true, mode), GuardMode::Off);
            assert_eq!(effective_mode(false, mode), mode);
        }
    }

    /// The mode the `http_client` source's client runs in, from `env`.
    fn source_mode_in(env: EnvLookup) -> GuardMode {
        effective_mode(read_local_deploy(env), GuardMode::Enforce)
    }

    #[test]
    fn source_mode_with_no_env_enforces() {
        let env: EnvLookup = |_| None;

        assert_eq!(source_mode_in(env), GuardMode::Enforce);
    }

    #[test]
    fn allow_internal_switch_leaves_sources_enforced() {
        let env: EnvLookup =
            |name| (name == "MEZMO_SSRF_GUARD_ALLOW_INTERNAL_DESTINATIONS").then(|| "TRUE".into());

        assert_eq!(source_mode_in(env), GuardMode::Enforce);
    }

    #[test]
    fn local_deploy_token_turns_source_guard_off() {
        // Presence is enough, whatever the value.
        let env: EnvLookup = |name| (name == "MEZMO_LOCAL_DEPLOY_AUTH_TOKEN").then(OsString::new);
        let with_switch: EnvLookup = |name| match name {
            "MEZMO_LOCAL_DEPLOY_AUTH_TOKEN" => Some("token".into()),
            "MEZMO_SSRF_GUARD_ALLOW_INTERNAL_DESTINATIONS" => Some("true".into()),
            _ => None,
        };

        for env in [env, with_switch] {
            assert_eq!(source_mode_in(env), GuardMode::Off);
        }
    }

    #[test]
    fn find_in_walks_through_io_error_payloads() {
        let wrapped = io::Error::other(Box::new(BlockedAddressError::new("10.0.0.5")) as BoxError);
        let outer = io::Error::other(wrapped);

        let found = BlockedAddressError::find_in(&outer).expect("found inside two io::Errors");

        assert_eq!(found.host(), "10.0.0.5");
        assert!(BlockedAddressError::find_in(&io::Error::other("unrelated")).is_none());
    }
}
