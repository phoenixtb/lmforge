//! "Test connection": what an address and a key are good for.
//!
//! Follows the refusals in `docs/contracts/http-auth.md`.

use std::time::Duration;

use reqwest::{Method, Response};
use serde::Serialize;
use serde_json::Value;

use crate::engine_client::EngineClient;

const TIMEOUT: Duration = Duration::from_secs(8);
/// Needs the right to manage the engine, and changes nothing.
const MANAGEMENT_READ: &str = "/lf/logs/list";

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Probe {
    Unreachable {
        reason: String,
    },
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

pub async fn probe(engine: &EngineClient, address: &str, key: Option<&str>) -> Probe {
    // Without the key: it should not go to something that is no engine.
    let health = engine.request_to(address, None, Method::GET, "/health", TIMEOUT);
    let version = match health.await {
        Err(reason) => return Probe::Unreachable { reason },
        Ok(res) => json(res).await["version"].as_str().map(str::to_string),
    };
    let Some(version) = version else {
        return Probe::NotLmforge;
    };
    let read = engine.request_to(address, key, Method::GET, MANAGEMENT_READ, TIMEOUT);
    let res = match read.await {
        Err(reason) => return Probe::Unreachable { reason },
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
        Some("management_key_required" | "missing_or_invalid_api_key") if key.is_some() => {
            Probe::KeyRefused
        }
        Some("management_key_required") => Probe::WorksWithoutKey { version },
        Some("missing_or_invalid_api_key") => Probe::KeyNeeded,
        _ => Probe::Unclear {
            status: status.as_u16(),
        },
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

    const HEALTH: &str = r#"{"status":"ok","version":"0.3.1"}"#;

    /// The result for an engine that answers the management read like this.
    async fn probe_with(key: Option<&str>, status: &str, code: &str) -> Probe {
        let (listener, client) = engine().await;
        let address = client.address();
        let refusal = format!(r#"{{"error":{{"message":"…","code":"{code}"}}}}"#);
        let (result, ()) = tokio::join!(probe(&client, &address, key), async {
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
            let address = client.address();
            let page = response("200 OK", body);
            let probing = probe(&client, &address, Some("s3cret"));
            let (result, sent) = tokio::join!(probing, answer(&listener, &page));
            assert_eq!(result, Probe::NotLmforge);
            assert!(!sent.contains("s3cret"));
        }
    }

    #[tokio::test]
    async fn an_address_where_nothing_listens_is_unreachable() {
        let (listener, client) = engine().await;
        drop(listener);
        let result = probe(&client, &client.address(), None).await;
        assert!(matches!(result, Probe::Unreachable { .. }), "{result:?}");
    }
}
