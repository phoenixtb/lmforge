//! "Test connection": what an address and a key are good for.
//!
//! Follows the refusals in `docs/contracts/http-auth.md`.

use std::time::Duration;

use reqwest::{Method, Response};
use serde::Serialize;
use serde_json::Value;

use crate::certificate::fingerprint_at;
use crate::engine_client::Target;

const TIMEOUT: Duration = Duration::from_secs(8);
/// Needs the right to manage the engine, and changes nothing.
const MANAGEMENT_READ: &str = "/lf/logs/list";

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Probe {
    NoCertificateForName {
        reason: String,
    },
    Unreachable {
        reason: String,
    },
    /// The certificate is not for this name, or of an authority this computer does not know,
    /// or not the one the user trusted.
    CertificateRefused {
        reason: String,
        /// What the user can compare and then trust.
        fingerprint: Option<String>,
    },
    /// A proxy answers that it does not reach the engine.
    EngineBehindProxyDown,
    /// Something answers, but it is no LMForge engine.
    NotLmforge,
    /// The engine does not know the host name of the address.
    HostNotAllowed,
    KeyNeeded,
    KeyRefused,
    /// Works without a key, as long as nothing is changed.
    WorksWithoutKey {
        version: String,
    },
    /// The key runs models, but does not manage the engine.
    RunsModels {
        version: String,
    },
    Manages {
        version: String,
    },
    /// An LMForge engine with an answer this app does not know.
    Unclear {
        status: u16,
    },
}

pub async fn probe(engine: &Target) -> Probe {
    match ask(engine).await {
        Probe::CertificateRefused { reason, .. } => Probe::CertificateRefused {
            reason,
            fingerprint: fingerprint_at(engine.address(), TIMEOUT).await,
        },
        probe => probe,
    }
}

async fn ask(engine: &Target) -> Probe {
    // Without the key: it should not go to something that is no engine.
    let keyless = engine.without_key();
    let health = match keyless.request(Method::GET, "/health", TIMEOUT).await {
        Err(reason) => return no_answer(reason),
        Ok(res) => res,
    };
    let status = health.status().as_u16();
    // An engine that is not ready answers 503 as well, but with its version.
    let Some(version) = json(health).await["version"].as_str().map(str::to_string) else {
        return match status {
            502..=504 => Probe::EngineBehindProxyDown,
            _ => Probe::NotLmforge,
        };
    };
    let read = engine.request(Method::GET, MANAGEMENT_READ, TIMEOUT);
    let res = match read.await {
        Err(reason) => return no_answer(reason),
        Ok(res) => res,
    };
    let status = res.status();
    if status.is_success() {
        return Probe::Manages { version };
    }
    match json(res).await["error"]["code"].as_str() {
        Some("host_not_allowed") => Probe::HostNotAllowed,
        Some("admin_key_required") => Probe::RunsModels { version },
        // The engine treats a key it does not know like no key.
        Some("management_key_required" | "missing_or_invalid_api_key") if engine.has_key() => {
            Probe::KeyRefused
        }
        Some("management_key_required") => Probe::WorksWithoutKey { version },
        Some("missing_or_invalid_api_key") => Probe::KeyNeeded,
        _ => Probe::Unclear {
            status: status.as_u16(),
        },
    }
}

/// `reason` is the chain of causes, in the words of rustls. An alert is the other
/// side ending the handshake, as a proxy does that has no certificate for the name.
fn no_answer(reason: String) -> Probe {
    if reason.contains("invalid peer certificate") {
        Probe::CertificateRefused {
            reason,
            fingerprint: None,
        }
    } else if reason.contains("received fatal alert") {
        Probe::NoCertificateForName { reason }
    } else {
        Probe::Unreachable { reason }
    }
}

/// The body, or null if it is no JSON.
async fn json(res: Response) -> Value {
    res.json().await.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_client::tests::{answer, engine, response};

    fn target(address: &str, key: Option<&str>) -> Target {
        Target::new(address, None, key.map(str::to_string)).unwrap()
    }

    const HEALTH: &str = r#"{"status":"ok","version":"0.3.1"}"#;

    /// The result for an engine that answers the management read like this.
    async fn probe_with(key: Option<&str>, status: &str, code: &str) -> Probe {
        let (listener, client) = engine().await;
        let target = target(&client.address(), key);
        let refusal = format!(r#"{{"error":{{"message":"…","code":"{code}"}}}}"#);
        let (result, ()) = tokio::join!(probe(&target), async {
            let health = answer(&listener, &response("200 OK", HEALTH)).await;
            assert!(health.starts_with("GET /health ") && !health.contains("authorization"));
            let read = answer(&listener, &response(status, &refusal)).await;
            assert!(read.starts_with("GET /lf/logs/list "));
            assert_eq!(read.contains("authorization: Bearer"), key.is_some());
        });
        result
    }

    #[tokio::test]
    async fn each_answer_of_an_engine_is_told_apart() {
        let version = || "0.3.1".to_string();
        let no_key = "missing_or_invalid_api_key";
        let manage = "management_key_required";
        for (key, status, code, expected) in [
            (
                Some("k"),
                "200 OK",
                "",
                Probe::Manages { version: version() },
            ),
            (None, "200 OK", "", Probe::Manages { version: version() }),
            (None, "401 Unauthorized", no_key, Probe::KeyNeeded),
            (Some("k"), "401 Unauthorized", no_key, Probe::KeyRefused),
            (Some("k"), "401 Unauthorized", manage, Probe::KeyRefused),
            (
                None,
                "401 Unauthorized",
                manage,
                Probe::WorksWithoutKey { version: version() },
            ),
            (
                Some("k"),
                "403 Forbidden",
                "admin_key_required",
                Probe::RunsModels { version: version() },
            ),
            (
                None,
                "403 Forbidden",
                "host_not_allowed",
                Probe::HostNotAllowed,
            ),
            (None, "502 Bad Gateway", "", Probe::Unclear { status: 502 }),
        ] {
            assert_eq!(probe_with(key, status, code).await, expected, "{code}");
        }
    }

    #[tokio::test]
    async fn something_else_at_the_address_never_gets_the_key() {
        for body in ["<html>router</html>", r#"{"status":"ok"}"#] {
            let (listener, client) = engine().await;
            let target = target(&client.address(), Some("s3cret"));
            let page = response("200 OK", body);
            let probing = probe(&target);
            let (result, sent) = tokio::join!(probing, answer(&listener, &page));
            assert_eq!(result, Probe::NotLmforge);
            assert!(!sent.contains("s3cret"));
        }
    }

    #[tokio::test]
    async fn an_engine_that_is_not_ready_is_no_proxy_without_an_engine() {
        for (status, body, expected) in [
            ("502 Bad Gateway", "", Probe::EngineBehindProxyDown),
            ("503 Service Unavailable", HEALTH, Probe::KeyNeeded),
        ] {
            let (listener, client) = engine().await;
            let target = target(&client.address(), None);
            let refusal = r#"{"error":{"code":"missing_or_invalid_api_key"}}"#;
            let (result, ()) = tokio::join!(probe(&target), async {
                answer(&listener, &response(status, body)).await;
                if expected == Probe::KeyNeeded {
                    answer(&listener, &response("401 Unauthorized", refusal)).await;
                }
            });
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn a_refused_certificate_is_told_apart_from_no_answer() {
        let refused = "client error (Connect): invalid peer certificate: UnknownIssuer";
        let alert = "client error (Connect): received fatal alert: InternalError";
        let closed = "client error (Connect): tcp connect error: Connection refused";
        assert!(matches!(
            no_answer(refused.into()),
            Probe::CertificateRefused { .. }
        ));
        assert!(matches!(
            no_answer(alert.into()),
            Probe::NoCertificateForName { .. }
        ));
        assert!(matches!(
            no_answer(closed.into()),
            Probe::Unreachable { .. }
        ));
    }

    #[tokio::test]
    async fn an_address_where_nothing_listens_is_unreachable() {
        let (listener, client) = engine().await;
        drop(listener);
        let result = probe(&target(&client.address(), None)).await;
        assert!(matches!(result, Probe::Unreachable { .. }), "{result:?}");
    }
}
