//! How commands talk to the daemon on this machine.

use std::time::Duration;

use anyhow::Result;
use reqwest::{RequestBuilder, Response};

use crate::config::LmForgeConfig;

/// A daemon that runs accepts at once. Windows takes about two seconds to say that
/// nothing listens on a port, longer than some callers wait for the whole answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Sends the key from the configuration with every request: a daemon with
/// `trusted_networks = []` does not trust its own machine either.
pub struct DaemonClient {
    http: reqwest::Client,
    port: u16,
    key: Option<String>,
}

impl DaemonClient {
    /// `timeout` covers a whole request; pass `None` for one that streams.
    pub fn new(config: &LmForgeConfig, timeout: Option<Duration>) -> Result<Self> {
        let mut http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT);
        if let Some(timeout) = timeout {
            http = http.timeout(timeout);
        }
        let (api_key, admin_key) = config.keys();
        Ok(Self {
            http: http.build()?,
            port: config.port,
            key: admin_key.or(api_key),
        })
    }

    pub fn get(&self, path: &str) -> RequestBuilder {
        self.authorized(self.http.get(self.url(path)))
    }

    pub fn post(&self, path: &str) -> RequestBuilder {
        self.authorized(self.http.post(self.url(path)))
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn authorized(&self, request: RequestBuilder) -> RequestBuilder {
        match &self.key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    }
}

/// Why the daemon did not do it, in its own words. Some answers have the reason
/// as `error.message`, older ones as `error`.
pub async fn refusal(response: Response) -> String {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let error = &json["error"];
    match error["message"].as_str().or(error.as_str()) {
        Some(reason) => reason.to_string(),
        None => format!("HTTP {status} {body}").trim_end().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `Authorization` header of a request with these keys in the file.
    fn sent(api_key: Option<&str>, admin_key: Option<&str>) -> Option<String> {
        let mut config = LmForgeConfig::default();
        config.api_key = api_key.map(String::from);
        config.admin_key = admin_key.map(String::from);
        let client = DaemonClient::new(&config, None).unwrap();
        let request = client.get("/lf/status").build().unwrap();
        assert_eq!(request.url().as_str(), "http://127.0.0.1:11430/lf/status");
        let header = request.headers().get("authorization")?;
        Some(header.to_str().unwrap().to_string())
    }

    #[test]
    fn a_command_sends_the_key_that_may_do_the_most() {
        assert_eq!(sent(None, None), None);
        assert_eq!(sent(Some("api"), None).unwrap(), "Bearer api");
        assert_eq!(sent(Some("api"), Some("admin")).unwrap(), "Bearer admin");
    }
}
