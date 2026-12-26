//! Which `Host` and `Origin` headers the API accepts.
//!
//! A web page can make its visitor's browser send requests to the daemon, and
//! those arrive from an address the daemon trusts. Two checks stop that:
//!
//! - **Origin.** Browsers add `Origin` to every request a page can read across
//!   origins and to every one that is not GET or HEAD. A page the daemon does
//!   not know is refused, before the request has any effect.
//! - **Host.** With DNS rebinding a page's own domain resolves to the daemon.
//!   To the browser that is the same origin, and a GET then carries no header
//!   that gives it away. The `Host` does: it is the attacker's domain. Only
//!   names an attacker cannot register in public DNS are accepted.

use axum::http::{HeaderMap, Uri, header};

/// Pages of the desktop app: production on macOS and Linux, production on
/// Windows (with and without `useHttpsScheme`), and the vite dev server.
const APP_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:1420",
];

#[derive(Debug, Clone, Default)]
pub struct OriginPolicy {
    allowed_origins: Vec<String>,
    allowed_hosts: Vec<String>,
}

impl OriginPolicy {
    /// `machine_name` is this machine's hostname, accepted as a `Host` in its
    /// full and its short form.
    pub fn new(
        cors_allowed_origins: &[String],
        allowed_hosts: &[String],
        machine_name: Option<String>,
    ) -> Self {
        let normalize = |s: &String| s.trim().trim_end_matches('/').to_ascii_lowercase();
        Self {
            allowed_origins: cors_allowed_origins.iter().map(normalize).collect(),
            allowed_hosts: allowed_hosts
                .iter()
                .chain(machine_name.as_ref())
                .map(|name| normalize(name).trim_end_matches('.').to_string())
                .filter(|name| !name.is_empty())
                .collect(),
        }
    }

    /// Whether a page of `origin` may call the daemon it reached as `host`
    /// (`name[:port]`).
    pub fn allows_origin(&self, origin: &str, host: Option<&str>) -> bool {
        let origin = origin.trim().to_ascii_lowercase();
        if APP_ORIGINS.contains(&origin.as_str()) || self.allowed_origins.contains(&origin) {
            return true;
        }
        // A page the daemon served itself (`/ui`). Dashboards up to 0.3.0 call
        // `localhost` also when they were opened as `127.0.0.1`.
        let served_from = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"));
        let (Some(served_from), Some(host)) = (served_from, host) else {
            return false;
        };
        let host = host.to_ascii_lowercase();
        let (page_name, page_port) = split_port(served_from);
        let (host_name, host_port) = split_port(&host);
        served_from == host
            || (page_port == host_port
                && is_loopback_name(page_name)
                && is_loopback_name(host_name))
    }

    /// Whether `host` (`name[:port]`) is a name or address this daemon can
    /// legitimately be reached by.
    pub fn allows_host(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        let name = split_port(&host).0.trim_end_matches('.');
        let is_ip = name
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok();
        is_ip
            // `localhost`, container and compose names: no public domain.
            || (!name.is_empty() && !name.contains('.'))
            // Reserved for local use, so nobody can register them.
            || [".localhost", ".local", ".internal"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
            || self.allowed_hosts.iter().any(|allowed| allowed == name)
    }
}

/// The `name[:port]` a request was sent to: `Host`, or `:authority` in HTTP/2.
pub fn request_host<'a>(headers: &'a HeaderMap, uri: &'a Uri) -> Option<&'a str> {
    match headers.get(header::HOST) {
        // An unreadable Host must not pass as "no Host".
        Some(host) => Some(host.to_str().unwrap_or("invalid.invalid")),
        None => uri.authority().map(|a| a.as_str()),
    }
}

/// Split `name[:port]`; IPv6 addresses are bracketed when a port follows.
fn split_port(host: &str) -> (&str, Option<&str>) {
    match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') || name.ends_with(']') => (name, Some(port)),
        _ => (host, None),
    }
}

fn is_loopback_name(name: &str) -> bool {
    matches!(name, "localhost" | "127.0.0.1" | "[::1]")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> OriginPolicy {
        OriginPolicy::new(
            &["https://tools.example/".to_string()],
            &["LMForge.Example".to_string()],
            Some("box.lan.example".to_string()),
        )
    }

    #[test]
    fn pages_of_the_app_the_daemon_and_configured_origins_are_allowed() {
        for (origin, host) in [
            ("tauri://localhost", "localhost:11430"),
            ("http://tauri.localhost", "localhost:11430"),
            ("https://tauri.localhost", "localhost:11430"),
            ("http://localhost:1420", "localhost:11430"),
            ("https://tools.example", "localhost:11430"),
            ("http://localhost:11430", "localhost:11430"),
            ("http://127.0.0.1:11430", "localhost:11430"),
            ("http://[::1]:11430", "localhost:11430"),
            ("http://192.168.1.5:11430", "192.168.1.5:11430"),
            ("https://lmforge.example", "lmforge.example"),
        ] {
            assert!(policy().allows_origin(origin, Some(host)), "{origin}");
        }
    }

    #[test]
    fn pages_of_other_origins_are_refused() {
        for origin in [
            "https://evil.example",
            "http://localhost:3000",
            "http://127.0.0.1:8080",
            "http://192.168.1.5:11430",
            "http://localhost.evil.example:11430",
            "null",
            "",
        ] {
            assert!(
                !policy().allows_origin(origin, Some("localhost:11430")),
                "{origin}"
            );
        }
        assert!(!policy().allows_origin("http://localhost:11430", None));
    }

    #[test]
    fn addresses_and_names_that_cannot_be_registered_are_allowed_hosts() {
        for host in [
            "127.0.0.1:11430",
            "192.168.4.17:11430",
            "[::1]:11430",
            "[fd00::1]",
            "localhost:11430",
            "LOCALHOST",
            "api.localhost:11430",
            "lmforge:11430",
            "host.docker.internal:11430",
            "studio.local:11430",
            "box.lan.example:11430",
            "lmforge.example",
            "lmforge.example.:11430",
        ] {
            assert!(policy().allows_host(host), "{host}");
        }
    }

    #[test]
    fn registrable_domains_are_not_allowed_hosts() {
        for host in [
            "evil.example:11430",
            "localhost.evil.example",
            "127.0.0.1.nip.example:11430",
            "lmforge.example.evil.example",
            "notlocal.example",
            "",
            ":11430",
        ] {
            assert!(!policy().allows_host(host), "{host}");
        }
    }
}
