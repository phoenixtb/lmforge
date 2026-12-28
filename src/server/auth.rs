//! Request authorization: which caller may use which route.
//!
//! Every route belongs to a [`Tier`], set where the route is registered
//! (`server::api_routes`). A request passes when
//!
//! | Tier         | without a key                                      | with the admin key |
//! |--------------|----------------------------------------------------|--------------------|
//! | `Public`     | always                                             | always             |
//! | `Inference`  | client in `trusted_networks`                       | always             |
//! | `Management` | client in `trusted_networks` and `management_networks` | always         |
//! | `Loopback`   | loopback client in `trusted_networks`              | loopback client    |
//!
//! `api_key` is the admin key unless `admin_key` is set. Then it opens the
//! `Inference` tier only, and counts as no key on the tiers below it.
//!
//! The address of a request that came through a proxy is unknown: the
//! connection is the proxy's, often on this machine. It is in no network, and
//! not loopback, see [`came_through_a_proxy`].
//!
//! On top of that, web pages of unknown origins are refused, and so are
//! keyless requests for a host name the daemon does not go by; see
//! [`super::origin`]. `unsafe_disable_auth` turns all of it off.
//!
//! The contract is documented in `docs/contracts/http-auth.md`.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, MatchedPath, State};
use axum::http::{HeaderMap, Method, Request, Response, StatusCode, header};
use axum::middleware::Next;
use axum::response::IntoResponse;
use ipnetwork::IpNetwork;
use tracing::{debug, warn};

use super::origin::{OriginPolicy, request_host};
use crate::config::LmForgeConfig;

/// What a route lets its caller do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Liveness, metrics and static files; reveals nothing private.
    Public,
    /// Run models and read the daemon's state.
    Inference,
    /// Change the daemon, its models or its settings, or read its logs.
    Management,
    /// Stop the daemon.
    Loopback,
}

/// Tier of every registered route, by method and route pattern.
#[derive(Debug, Clone, Default)]
pub struct RouteTiers(HashMap<(Method, &'static str), Tier>);

impl RouteTiers {
    pub fn insert(&mut self, method: Method, path: &'static str, tier: Tier) {
        self.0.insert((method, path), tier);
    }

    /// Fails closed: a request that matches no registered route is treated as
    /// a management request.
    fn of(&self, req: &Request<Body>) -> Tier {
        // The dashboard's files are a nested service, not a registered route.
        // They must load before the user has supplied credentials.
        let path = req.uri().path();
        if path == "/ui" || path.starts_with("/ui/") {
            return Tier::Public;
        }
        let method = match req.method() {
            &Method::HEAD => Method::GET, // axum answers HEAD with the GET handler
            other => other.clone(),
        };
        req.extensions()
            .get::<MatchedPath>()
            .and_then(|matched| {
                self.0
                    .iter()
                    .find(|((m, p), _)| *m == method && *p == matched.as_str())
            })
            .map_or(Tier::Management, |(_, tier)| *tier)
    }
}

/// Why a request was refused. The codes are part of the HTTP contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    KeyRequired,
    /// The same, for a client whose address is unknown.
    KeyRequiredThroughProxy,
    ManagementKeyRequired,
    AdminKeyRequired,
    LoopbackOnly,
    OriginNotAllowed,
    HostNotAllowed,
}

impl Denial {
    fn status(self) -> StatusCode {
        match self {
            Self::KeyRequired | Self::KeyRequiredThroughProxy | Self::ManagementKeyRequired => {
                StatusCode::UNAUTHORIZED
            }
            Self::AdminKeyRequired
            | Self::LoopbackOnly
            | Self::OriginNotAllowed
            | Self::HostNotAllowed => StatusCode::FORBIDDEN,
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::KeyRequired | Self::KeyRequiredThroughProxy => "missing_or_invalid_api_key",
            Self::ManagementKeyRequired => "management_key_required",
            Self::AdminKeyRequired => "admin_key_required",
            Self::LoopbackOnly => "loopback_only",
            Self::OriginNotAllowed => "origin_not_allowed",
            Self::HostNotAllowed => "host_not_allowed",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::KeyRequired => {
                "Unauthorized: this address is not in trusted_networks and a valid Bearer token \
                 was not supplied."
            }
            Self::KeyRequiredThroughProxy => {
                "Unauthorized: this request came through a proxy, so trusted_networks does not apply \
                 to it, and a valid Bearer token was not supplied."
            }
            Self::ManagementKeyRequired => {
                "Unauthorized: this request changes the daemon or reads its logs. Send the admin key \
                 (admin_key in config.toml, or api_key when there is none) as a Bearer token, or add \
                 this address to management_networks."
            }
            Self::AdminKeyRequired => {
                "Forbidden: the API key runs models, but this request changes the daemon or reads its \
                 logs. Send admin_key from config.toml instead."
            }
            Self::LoopbackOnly => {
                "Forbidden: only the machine the daemon runs on may make this request, and not \
                 through a proxy."
            }
            Self::OriginNotAllowed => {
                "Forbidden: web pages of this origin may not call the daemon. Add the origin to \
                 cors_allowed_origins in config.toml to allow it."
            }
            Self::HostNotAllowed => {
                "Forbidden: the daemon does not know the host name in this request. Add it to \
                 allowed_hosts in config.toml, use the IP address, or send a key."
            }
        }
    }
}

impl IntoResponse for Denial {
    fn into_response(self) -> Response<Body> {
        let kind = match self.status() {
            StatusCode::UNAUTHORIZED => "unauthorized",
            _ => "forbidden",
        };
        let body = serde_json::json!({ "error": {
            "message": self.message(),
            "type": kind,
            "code": self.code(),
        }});
        let mut resp = (
            self.status(),
            [(header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response();
        if self.status() == StatusCode::UNAUTHORIZED {
            resp.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        resp
    }
}

/// The parts of a request the policy looks at.
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    /// `None` when it is unknown.
    pub ip: Option<IpAddr>,
    /// Raw `Authorization` header.
    pub authorization: Option<&'a str>,
    /// `name[:port]` the request was sent to.
    pub host: Option<&'a str>,
    /// Raw `Origin` header.
    pub origin: Option<&'a str>,
}

/// What a valid key lets its holder do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyRole {
    /// Run models and read state.
    Api,
    /// Everything.
    Admin,
}

/// The daemon's keys. A blank one counts as not set: it would be matched by a
/// blank token.
#[derive(Clone, Default)]
pub struct Keys {
    api: Option<String>,
    admin: Option<String>,
}

impl Keys {
    pub fn new(api: Option<String>, admin: Option<String>) -> Self {
        let set = |key: Option<String>| key.filter(|key| !key.trim().is_empty());
        Self {
            api: set(api),
            admin: set(admin),
        }
    }

    pub fn has_api_key(&self) -> bool {
        self.api.is_some()
    }

    pub fn has_admin_key(&self) -> bool {
        self.admin.is_some()
    }

    /// Whether `admin_key` is set but, being equal to `api_key`, separates nothing.
    pub fn are_equal(&self) -> bool {
        self.admin.is_some() && self.admin == self.api
    }

    fn role_of(&self, authorization: Option<&str>) -> Option<KeyRole> {
        let token = authorization?.strip_prefix("Bearer ")?;
        let is = |key: &Option<String>| key.as_deref().is_some_and(|key| same_key(key, token));
        if is(&self.admin) {
            Some(KeyRole::Admin)
        } else if is(&self.api) {
            Some(match self.admin {
                Some(_) => KeyRole::Api,
                None => KeyRole::Admin,
            })
        } else {
            None
        }
    }
}

/// Pre-parsed auth policy. Built once at startup, shared via `Arc`.
#[derive(Clone)]
pub struct AuthPolicy {
    keys: Keys,
    trusted_networks: Vec<IpNetwork>,
    management_networks: Vec<IpNetwork>,
    unsafe_disable_auth: bool,
    pub origins: OriginPolicy,
}

impl AuthPolicy {
    /// Build the policy from the config. The keys are passed separately because
    /// the environment can override the configured ones.
    pub fn from_config(keys: Keys, config: &LmForgeConfig) -> Self {
        Self {
            keys,
            trusted_networks: parse_networks("trusted_networks", &config.trusted_networks),
            management_networks: parse_networks("management_networks", &config.management_networks),
            unsafe_disable_auth: config.unsafe_disable_auth,
            origins: OriginPolicy::new(
                &config.cors_allowed_origins,
                &config.allowed_hosts,
                sysinfo::System::host_name(),
            ),
        }
    }

    /// Decide on a request for a route of `tier`.
    pub fn check(&self, tier: Tier, caller: Caller<'_>) -> Result<(), Denial> {
        if tier == Tier::Public || self.unsafe_disable_auth {
            return Ok(());
        }
        if let Some(origin) = caller.origin
            && !self.origins.allows_origin(origin, caller.host)
        {
            return Err(Denial::OriginNotAllowed);
        }

        // An IPv4 client of a dual-stack socket shows up as ::ffff:a.b.c.d.
        let ip = caller.ip.map(|ip| ip.to_canonical());
        if tier == Tier::Loopback && !ip.is_some_and(|ip| ip.is_loopback()) {
            return Err(Denial::LoopbackOnly);
        }
        match self.keys.role_of(caller.authorization) {
            Some(KeyRole::Admin) => Ok(()),
            Some(KeyRole::Api) if tier == Tier::Inference => Ok(()),
            // Sending the API key must not get in the way of a client that may
            // do this without any key.
            Some(KeyRole::Api) => self
                .check_without_key(tier, ip, caller.host)
                .map_err(|_| Denial::AdminKeyRequired),
            None => self.check_without_key(tier, ip, caller.host),
        }
    }

    fn check_without_key(
        &self,
        tier: Tier,
        ip: Option<IpAddr>,
        host: Option<&str>,
    ) -> Result<(), Denial> {
        if !contains(&self.trusted_networks, ip) {
            return Err(match ip {
                Some(_) => Denial::KeyRequired,
                None => Denial::KeyRequiredThroughProxy,
            });
        }
        if tier == Tier::Management && !contains(&self.management_networks, ip) {
            return Err(Denial::ManagementKeyRequired);
        }
        // Clients that send no Host at all are not browsers.
        if host.is_some_and(|h| !self.origins.allows_host(h)) {
            return Err(Denial::HostNotAllowed);
        }
        Ok(())
    }
}

/// Invalid CIDR strings are logged and dropped: startup must not fail on a
/// typo, and a dropped entry only ever trusts fewer clients.
fn parse_networks(setting: &str, networks: &[String]) -> Vec<IpNetwork> {
    networks
        .iter()
        .filter_map(|s| match s.parse::<IpNetwork>() {
            Ok(network) => Some(network),
            Err(e) => {
                warn!(cidr = %s, error = %e, "Skipping invalid CIDR in {setting}");
                None
            }
        })
        .collect()
}

/// An unknown address is only in `0.0.0.0/0`, which stands for everyone.
fn contains(networks: &[IpNetwork], ip: Option<IpAddr>) -> bool {
    networks.iter().any(|network| match ip {
        Some(ip) => network.contains(ip),
        None => network.is_ipv4() && network.prefix() == 0,
    })
}

/// Whether a proxy passed the request on. Only the presence of a header counts:
/// a client can write anything into it, but all it can do is lose trust.
///
/// Some proxies add none of these, nginx among them unless told to. Their
/// requests look like those of a local program.
fn came_through_a_proxy(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        let name = name.as_str(); // always lower case
        matches!(name, "forwarded" | "via" | "x-real-ip") || name.starts_with("x-forwarded-")
    })
}

/// Compare without stopping at the first difference, so response times do not
/// tell how much of a guessed key was right. The length is not hidden.
fn same_key(expected: &str, given: &str) -> bool {
    let difference = expected
        .bytes()
        .zip(given.bytes())
        .fold(0u8, |acc, (a, b)| std::hint::black_box(acc | (a ^ b)));
    expected.len() == given.len() && difference == 0
}

/// State of [`auth_layer`].
#[derive(Clone)]
pub struct AuthState {
    pub policy: Arc<AuthPolicy>,
    pub tiers: Arc<RouteTiers>,
}

/// Axum middleware: refuses requests that fail the policy.
///
/// Must be added with `Router::layer`, which runs it after routing, so the
/// matched route is known. Requires the server to be started with
/// `into_make_service_with_connect_info::<SocketAddr>()` so the client address
/// is available; without it the address counts as unknown.
pub async fn auth_layer(
    State(auth): State<AuthState>,
    req: Request<Body>,
    next: Next,
) -> Response<Body> {
    match authorize(&auth, &req) {
        Ok(()) => next.run(req).await,
        Err(denial) => {
            super::metrics::observe_auth_rejection();
            denial.into_response()
        }
    }
}

fn authorize(auth: &AuthState, req: &Request<Body>) -> Result<(), Denial> {
    let tier = auth.tiers.of(req);
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let proxied = came_through_a_proxy(req.headers());
    // An unreadable header must count as present, not as absent.
    let text = |name| {
        req.headers()
            .get(name)
            .map(|v: &header::HeaderValue| v.to_str().unwrap_or("invalid"))
    };
    let caller = Caller {
        ip: peer.filter(|_| !proxied),
        authorization: text(header::AUTHORIZATION),
        host: request_host(req.headers(), req.uri()),
        origin: text(header::ORIGIN),
    };
    auth.policy.check(tier, caller).inspect_err(|denial| {
        debug!(
            ?peer,
            proxied,
            ?tier,
            code = denial.code(),
            "Request refused"
        );
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOPBACK: &str = "127.0.0.1";
    const LAN: &str = "192.168.1.42";
    const OUTSIDE: &str = "8.8.8.8";

    fn policy(api_key: Option<&str>, change: impl FnOnce(&mut LmForgeConfig)) -> AuthPolicy {
        let mut config = LmForgeConfig::default();
        change(&mut config);
        AuthPolicy::from_config(Keys::new(api_key.map(String::from), None), &config)
    }

    /// The API key is `api`, the admin key `admin`.
    fn with_admin_key(change: impl FnOnce(&mut LmForgeConfig)) -> AuthPolicy {
        let mut config = LmForgeConfig::default();
        change(&mut config);
        let keys = Keys::new(Some("api".into()), Some("admin".into()));
        AuthPolicy::from_config(keys, &config)
    }

    fn caller<'a>(ip: &str, authorization: Option<&'a str>) -> Caller<'a> {
        Caller {
            ip: Some(ip.parse().unwrap()),
            authorization,
            host: Some("localhost:11430"),
            origin: None,
        }
    }

    fn through_a_proxy(authorization: Option<&str>) -> Caller<'_> {
        Caller {
            ip: None,
            ..caller(LOOPBACK, authorization)
        }
    }

    /// Every tier × client × key combination with the default networks.
    #[test]
    fn decision_matrix() {
        use Denial::*;
        use Tier::*;
        let with_key = policy(Some("s3cret"), |_| {});
        let right = Some("Bearer s3cret");
        for key in [None, Some("Bearer wrong"), Some("s3cret"), Some("Bearer ")] {
            for (tier, ip, expected) in [
                (Public, OUTSIDE, Ok(())),
                (Inference, LOOPBACK, Ok(())),
                (Inference, LAN, Ok(())),
                (Inference, OUTSIDE, Err(KeyRequired)),
                (Management, LOOPBACK, Ok(())),
                (Management, LAN, Err(ManagementKeyRequired)),
                (Management, OUTSIDE, Err(KeyRequired)),
                (Loopback, LOOPBACK, Ok(())),
                (Loopback, LAN, Err(LoopbackOnly)),
                (Loopback, OUTSIDE, Err(LoopbackOnly)),
            ] {
                assert_eq!(
                    with_key.check(tier, caller(ip, key)),
                    expected,
                    "{tier:?} {ip} {key:?}"
                );
            }
        }
        for tier in [Public, Inference, Management] {
            for ip in [LOOPBACK, LAN, OUTSIDE] {
                assert_eq!(with_key.check(tier, caller(ip, right)), Ok(()));
            }
        }
        assert_eq!(with_key.check(Loopback, caller(LOOPBACK, right)), Ok(()));
        assert_eq!(
            with_key.check(Loopback, caller(LAN, right)),
            Err(LoopbackOnly)
        );
    }

    /// The same with an admin key: what each key opens on each tier.
    #[test]
    fn decision_matrix_with_an_admin_key() {
        use Denial::*;
        use Tier::*;
        let p = with_admin_key(|_| {});
        let api = Some("Bearer api");
        let admin = Some("Bearer admin");
        for (tier, ip, without, with_api, with_admin) in [
            (Public, OUTSIDE, Ok(()), Ok(()), Ok(())),
            (Inference, LOOPBACK, Ok(()), Ok(()), Ok(())),
            (Inference, LAN, Ok(()), Ok(()), Ok(())),
            (Inference, OUTSIDE, Err(KeyRequired), Ok(()), Ok(())),
            (Management, LOOPBACK, Ok(()), Ok(()), Ok(())),
            (
                Management,
                LAN,
                Err(ManagementKeyRequired),
                Err(AdminKeyRequired),
                Ok(()),
            ),
            (
                Management,
                OUTSIDE,
                Err(KeyRequired),
                Err(AdminKeyRequired),
                Ok(()),
            ),
            (Loopback, LOOPBACK, Ok(()), Ok(()), Ok(())),
            (
                Loopback,
                LAN,
                Err(LoopbackOnly),
                Err(LoopbackOnly),
                Err(LoopbackOnly),
            ),
        ] {
            let check = |key| p.check(tier, caller(ip, key));
            for wrong in [None, Some("Bearer wrong"), Some("admin"), Some("Bearer ")] {
                assert_eq!(check(wrong), without, "{tier:?} {ip} {wrong:?}");
            }
            assert_eq!(check(api), with_api, "{tier:?} {ip} api");
            assert_eq!(check(admin), with_admin, "{tier:?} {ip} admin");
        }
    }

    /// What each key opens on each tier, with the default networks.
    #[test]
    fn a_request_through_a_proxy_is_not_trusted_by_its_address() {
        use Denial::*;
        use Tier::*;
        let one_key = policy(Some("s3cret"), |_| {});
        let two_keys = with_admin_key(|_| {});
        let key = KeyRequiredThroughProxy;
        for (tier, without, with_api, with_admin) in [
            (Public, Ok(()), Ok(()), Ok(())),
            (Inference, Err(key), Ok(()), Ok(())),
            (Management, Err(key), Err(AdminKeyRequired), Ok(())),
            (
                Loopback,
                Err(LoopbackOnly),
                Err(LoopbackOnly),
                Err(LoopbackOnly),
            ),
        ] {
            for wrong in [None, Some("Bearer wrong"), Some("Bearer ")] {
                for p in [&one_key, &two_keys] {
                    assert_eq!(p.check(tier, through_a_proxy(wrong)), without, "{tier:?}");
                }
            }
            let check = |p: &AuthPolicy, token| p.check(tier, through_a_proxy(Some(token)));
            assert_eq!(check(&two_keys, "Bearer api"), with_api, "{tier:?}");
            assert_eq!(check(&two_keys, "Bearer admin"), with_admin, "{tier:?}");
            assert_eq!(check(&one_key, "Bearer s3cret"), with_admin, "{tier:?}");
        }
    }

    #[test]
    fn trusting_every_address_includes_requests_through_a_proxy() {
        let everyone = || vec!["0.0.0.0/0".to_string()];
        let p = policy(None, |c| c.trusted_networks = everyone());
        assert_eq!(p.check(Tier::Inference, through_a_proxy(None)), Ok(()));
        assert_eq!(
            p.check(Tier::Management, through_a_proxy(None)),
            Err(Denial::ManagementKeyRequired)
        );
        let p = policy(None, |c| {
            c.trusted_networks = everyone();
            c.management_networks = everyone();
        });
        assert_eq!(p.check(Tier::Management, through_a_proxy(None)), Ok(()));
        assert_eq!(
            p.check(Tier::Loopback, through_a_proxy(None)),
            Err(Denial::LoopbackOnly)
        );
    }

    /// `0.0.0.0` alone is one address that no client has.
    #[test]
    fn no_smaller_network_includes_an_unknown_address() {
        for network in ["0.0.0.0", "0.0.0.0/8", "127.0.0.0/8", "::/0", "::1/128"] {
            let p = policy(None, |c| c.trusted_networks = vec![network.into()]);
            assert_eq!(p.trusted_networks.len(), 1, "{network}");
            assert_eq!(
                p.check(Tier::Inference, through_a_proxy(None)),
                Err(Denial::KeyRequiredThroughProxy),
                "{network}"
            );
        }
    }

    #[test]
    fn proxy_headers_count_whatever_they_contain() {
        use header::{HeaderName, HeaderValue};
        for name in [
            "Forwarded",
            "Via",
            "X-Real-IP",
            "X-Forwarded-For",
            "X-Forwarded-Host",
            "X-Forwarded-Proto",
            "x-forwarded-server",
        ] {
            for value in [&b""[..], b"127.0.0.1", b"unknown", b"\xff"] {
                let name = HeaderName::from_bytes(name.as_bytes()).unwrap();
                let value = HeaderValue::from_bytes(value).unwrap();
                let headers = HeaderMap::from_iter([(name.clone(), value)]);
                assert!(came_through_a_proxy(&headers), "{name}");
            }
        }
    }

    #[test]
    fn other_headers_are_no_sign_of_a_proxy() {
        let names = ["host", "origin", "x-request-id", "x-forwarded", "x-via"];
        let headers = HeaderMap::from_iter(names.map(|name| {
            let name = header::HeaderName::from_static(name);
            (name, header::HeaderValue::from_static("127.0.0.1"))
        }));
        assert!(!came_through_a_proxy(&headers));
    }

    #[test]
    fn a_closed_daemon_is_managed_and_stopped_with_the_admin_key_only() {
        let p = with_admin_key(|c| c.trusted_networks.clear());
        let check = |tier, key| p.check(tier, caller(LOOPBACK, Some(key)));
        assert_eq!(check(Tier::Inference, "Bearer api"), Ok(()));
        for tier in [Tier::Management, Tier::Loopback] {
            assert_eq!(check(tier, "Bearer api"), Err(Denial::AdminKeyRequired));
            assert_eq!(check(tier, "Bearer admin"), Ok(()));
        }
    }

    #[test]
    fn admin_key_works_without_an_api_key() {
        let keys = Keys::new(None, Some("admin".into()));
        let p = AuthPolicy::from_config(keys, &LmForgeConfig::default());
        for tier in [Tier::Inference, Tier::Management] {
            assert_eq!(p.check(tier, caller(OUTSIDE, Some("Bearer admin"))), Ok(()));
            assert_eq!(
                p.check(tier, caller(OUTSIDE, None)),
                Err(Denial::KeyRequired)
            );
        }
    }

    #[test]
    fn a_blank_admin_key_is_no_admin_key() {
        for blank in ["", "  "] {
            let keys = Keys::new(Some("api".into()), Some(blank.into()));
            assert!(!keys.has_admin_key());
            let p = AuthPolicy::from_config(keys, &LmForgeConfig::default());
            assert_eq!(
                p.check(Tier::Management, caller(LAN, Some("Bearer api"))),
                Ok(())
            );
            let blank_token = format!("Bearer {blank}");
            assert_eq!(
                p.check(Tier::Management, caller(LAN, Some(&blank_token))),
                Err(Denial::ManagementKeyRequired)
            );
        }
    }

    #[test]
    fn equal_keys_behave_like_one() {
        let keys = Keys::new(Some("same".into()), Some("same".into()));
        assert!(keys.are_equal());
        let p = AuthPolicy::from_config(keys, &LmForgeConfig::default());
        assert_eq!(
            p.check(Tier::Management, caller(LAN, Some("Bearer same"))),
            Ok(())
        );
        assert!(!Keys::new(None, None).are_equal());
    }

    #[test]
    fn empty_trusted_networks_require_the_key_from_this_machine_too() {
        let p = policy(Some("s3cret"), |c| c.trusted_networks.clear());
        for tier in [Tier::Inference, Tier::Management, Tier::Loopback] {
            assert_eq!(
                p.check(tier, caller(LOOPBACK, None)),
                Err(Denial::KeyRequired)
            );
            assert_eq!(
                p.check(tier, caller(LOOPBACK, Some("Bearer s3cret"))),
                Ok(())
            );
        }
    }

    #[test]
    fn management_networks_open_management_to_more_clients() {
        let p = policy(None, |c| c.management_networks.push("172.17.0.0/16".into()));
        assert_eq!(
            p.check(Tier::Management, caller("172.17.0.1", None)),
            Ok(())
        );
        assert_eq!(
            p.check(Tier::Management, caller(LAN, None)),
            Err(Denial::ManagementKeyRequired)
        );
    }

    #[test]
    fn a_blank_key_is_no_key() {
        for blank in ["", "  "] {
            let p = policy(Some(blank), |_| {});
            for token in ["Bearer ", "Bearer   "] {
                assert_eq!(
                    p.check(Tier::Inference, caller(OUTSIDE, Some(token))),
                    Err(Denial::KeyRequired)
                );
            }
        }
    }

    #[test]
    fn ipv4_clients_of_a_dual_stack_socket_are_recognised() {
        let p = policy(None, |_| {});
        assert_eq!(
            p.check(Tier::Loopback, caller("::ffff:127.0.0.1", None)),
            Ok(())
        );
        assert_eq!(
            p.check(Tier::Inference, caller("::ffff:192.168.1.42", None)),
            Ok(())
        );
        assert_eq!(p.check(Tier::Management, caller("::1", None)), Ok(()));
    }

    #[test]
    fn a_foreign_page_is_refused_even_with_the_key() {
        let p = policy(Some("s3cret"), |_| {});
        for authorization in [None, Some("Bearer s3cret")] {
            let page = Caller {
                origin: Some("https://evil.example"),
                ..caller(LOOPBACK, authorization)
            };
            assert_eq!(
                p.check(Tier::Inference, page),
                Err(Denial::OriginNotAllowed)
            );
        }
    }

    /// DNS rebinding: to the browser this is a same-origin GET, so there is no
    /// Origin header. Only the Host gives it away.
    #[test]
    fn an_unknown_host_needs_the_key() {
        let p = policy(Some("s3cret"), |_| {});
        let rebound = |authorization| Caller {
            host: Some("evil.example:11430"),
            ..caller(LOOPBACK, authorization)
        };
        for tier in [Tier::Inference, Tier::Management, Tier::Loopback] {
            assert_eq!(
                p.check(tier, rebound(None)),
                Err(Denial::HostNotAllowed),
                "{tier:?}"
            );
            assert_eq!(p.check(tier, rebound(Some("Bearer s3cret"))), Ok(()));
        }
    }

    #[test]
    fn unsafe_disable_auth_allows_everything() {
        let p = policy(None, |c| c.unsafe_disable_auth = true);
        let page = Caller {
            origin: Some("https://evil.example"),
            host: Some("evil.example"),
            ..caller(OUTSIDE, None)
        };
        assert_eq!(p.check(Tier::Loopback, page), Ok(()));
    }

    #[test]
    fn invalid_cidr_strings_are_dropped() {
        let p = policy(None, |c| {
            c.trusted_networks = ["not-a-cidr", "127.0.0.0/8", "999.999/8"]
                .map(String::from)
                .to_vec();
        });
        assert_eq!(p.trusted_networks.len(), 1);
        assert_eq!(p.check(Tier::Inference, caller(LOOPBACK, None)), Ok(()));
        assert_eq!(
            p.check(Tier::Inference, caller(OUTSIDE, None)),
            Err(Denial::KeyRequired)
        );
    }

    #[test]
    fn default_networks_cover_a_typical_home_lan() {
        let p = policy(None, |_| {});
        for ip in ["::1", "192.168.1.5", "10.0.0.42", "172.20.0.99", "fd00::5"] {
            assert_eq!(p.check(Tier::Inference, caller(ip, None)), Ok(()), "{ip}");
        }
    }

    #[test]
    fn keys_are_compared_in_full() {
        assert!(same_key("s3cret", "s3cret"));
        for wrong in ["", "s", "s3cre", "s3crex", "x3cret", "s3cret2"] {
            assert!(!same_key("s3cret", wrong), "{wrong}");
        }
    }
}
