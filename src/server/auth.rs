//! Request authorization: which caller may use which route.
//!
//! Every route belongs to a [`Tier`], set where the route is registered
//! (`server::api_routes`). A request passes when
//!
//! | Tier         | without a key                                      | with the key |
//! |--------------|----------------------------------------------------|--------------|
//! | `Public`     | always                                             | always       |
//! | `Inference`  | client in `trusted_networks`                       | always       |
//! | `Management` | client in `trusted_networks` and `management_networks` | always   |
//! | `Loopback`   | loopback client in `trusted_networks`              | loopback client |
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
use axum::http::{Method, Request, Response, StatusCode, header};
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
    ManagementKeyRequired,
    LoopbackOnly,
    OriginNotAllowed,
    HostNotAllowed,
}

impl Denial {
    fn status(self) -> StatusCode {
        match self {
            Self::KeyRequired | Self::ManagementKeyRequired => StatusCode::UNAUTHORIZED,
            Self::LoopbackOnly | Self::OriginNotAllowed | Self::HostNotAllowed => {
                StatusCode::FORBIDDEN
            }
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::KeyRequired => "missing_or_invalid_api_key",
            Self::ManagementKeyRequired => "management_key_required",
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
            Self::ManagementKeyRequired => {
                "Unauthorized: this request changes the daemon or reads its logs. Send the API key \
                 as a Bearer token, or add this address to management_networks in config.toml."
            }
            Self::LoopbackOnly => {
                "Forbidden: only the machine the daemon runs on may make this request."
            }
            Self::OriginNotAllowed => {
                "Forbidden: web pages of this origin may not call the daemon. Add the origin to \
                 cors_allowed_origins in config.toml to allow it."
            }
            Self::HostNotAllowed => {
                "Forbidden: the daemon does not know the host name in this request. Add it to \
                 allowed_hosts in config.toml, use the IP address, or send the API key."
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
    pub ip: IpAddr,
    /// Raw `Authorization` header.
    pub authorization: Option<&'a str>,
    /// `name[:port]` the request was sent to.
    pub host: Option<&'a str>,
    /// Raw `Origin` header.
    pub origin: Option<&'a str>,
}

/// Pre-parsed auth policy. Built once at startup, shared via `Arc`.
#[derive(Debug, Clone)]
pub struct AuthPolicy {
    api_key: Option<String>,
    trusted_networks: Vec<IpNetwork>,
    management_networks: Vec<IpNetwork>,
    unsafe_disable_auth: bool,
    pub origins: OriginPolicy,
}

impl AuthPolicy {
    /// Build the policy from the config. `api_key` is passed separately because
    /// the environment can override the configured one.
    pub fn from_config(api_key: Option<String>, config: &LmForgeConfig) -> Self {
        Self {
            // A blank key would be matched by a blank token.
            api_key: api_key.filter(|key| !key.trim().is_empty()),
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
        let ip = caller.ip.to_canonical();
        let has_key = self.has_valid_key(caller.authorization);
        if tier == Tier::Loopback && !ip.is_loopback() {
            return Err(Denial::LoopbackOnly);
        }
        if has_key {
            return Ok(());
        }
        if !contains(&self.trusted_networks, ip) {
            return Err(Denial::KeyRequired);
        }
        if tier == Tier::Management && !contains(&self.management_networks, ip) {
            return Err(Denial::ManagementKeyRequired);
        }
        // Clients that send no Host at all are not browsers.
        if caller.host.is_some_and(|h| !self.origins.allows_host(h)) {
            return Err(Denial::HostNotAllowed);
        }
        Ok(())
    }

    fn has_valid_key(&self, authorization: Option<&str>) -> bool {
        let token = authorization.and_then(|h| h.strip_prefix("Bearer "));
        match (self.api_key.as_deref(), token) {
            (Some(expected), Some(token)) => same_key(expected, token),
            _ => false,
        }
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

fn contains(networks: &[IpNetwork], ip: IpAddr) -> bool {
    networks.iter().any(|network| network.contains(ip))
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
/// is available; without it the request counts as coming from outside.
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
    let ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip())
        .unwrap_or_else(|| {
            debug!("no ConnectInfo on request — treating it as external");
            IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
        });
    // An unreadable header must count as present, not as absent.
    let text = |name| {
        req.headers()
            .get(name)
            .map(|v: &header::HeaderValue| v.to_str().unwrap_or("invalid"))
    };
    let caller = Caller {
        ip,
        authorization: text(header::AUTHORIZATION),
        host: request_host(req.headers(), req.uri()),
        origin: text(header::ORIGIN),
    };
    auth.policy.check(tier, caller).inspect_err(|denial| {
        debug!(client_ip = %ip, ?tier, code = denial.code(), "Request refused");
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
        AuthPolicy::from_config(api_key.map(String::from), &config)
    }

    fn caller<'a>(ip: &str, authorization: Option<&'a str>) -> Caller<'a> {
        Caller {
            ip: ip.parse().unwrap(),
            authorization,
            host: Some("localhost:11430"),
            origin: None,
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
