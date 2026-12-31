//! The desktop app's one way to the engine (ADR-012).
//!
//! The page asks for a path. Address and key are added here, so nothing the page
//! does can send the key to another host. Bodies are passed on as they arrive.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::ipc::{Channel, InvokeResponseBody};
use tokio::sync::oneshot;

use crate::certificate;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest silence inside a request. Loading a large model sends nothing for minutes.
const READ_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Finds out that the other machine is gone long before the silence is too long.
const KEEPALIVE: Duration = Duration::from_secs(30);

/// A request of the page.
#[derive(Deserialize)]
pub struct PageRequest {
    /// Address of the engine the page was loaded for.
    pub engine: String,
    pub method: String,
    /// Path and query. Never a URL.
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    /// A key to try instead of the one in use.
    pub key: Option<String>,
}

/// What the page gets at once; the body follows through the channel.
#[derive(Debug, Serialize)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

/// An engine and how to reach it.
#[derive(Clone)]
pub struct Target {
    /// Without a trailing slash.
    address: String,
    key: Option<String>,
    http: reqwest::Client,
}

impl Target {
    /// `certificate`: fingerprint of the only one to accept.
    pub fn new(
        address: &str,
        certificate: Option<&str>,
        key: Option<String>,
    ) -> Result<Self, String> {
        let mut http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .tcp_keepalive(KEEPALIVE)
            // A redirect could lead the key to another host.
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some(fingerprint) = certificate {
            http = http.use_preconfigured_tls(certificate::accept_only(fingerprint)?);
        }
        Ok(Self {
            address: address.to_string(),
            key,
            http: http.build().map_err(|e| describe(&e))?,
        })
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn has_key(&self) -> bool {
        self.key.is_some()
    }

    pub fn without_key(&self) -> Self {
        Self {
            key: None,
            ..self.clone()
        }
    }

    /// A request of the app itself.
    pub async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        timeout: Duration,
    ) -> Result<reqwest::Response, String> {
        let mut request = self
            .http
            .request(method, url(&self.address, path)?)
            .timeout(timeout);
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        request.send().await.map_err(|e| describe(&e))
    }
}

pub struct EngineClient {
    /// The engine in use.
    target: Mutex<Target>,
    /// Another engine is in use now.
    pub switched: tokio::sync::Notify,
    /// Requests of the page by the id of their channel. Dropping an entry cancels its request.
    running: Mutex<HashMap<u32, oneshot::Sender<()>>>,
}

impl EngineClient {
    pub fn new(target: Target) -> Self {
        Self {
            target: Mutex::new(target),
            switched: tokio::sync::Notify::new(),
            running: Mutex::default(),
        }
    }

    /// Use another engine from now on. What the page still waits for is cancelled.
    pub fn connect(&self, target: Target) {
        *self.target() = target;
        self.cancel_all();
        self.switched.notify_one();
    }

    pub fn address(&self) -> String {
        self.target().address.clone()
    }

    pub fn has_key(&self) -> bool {
        self.target().key.is_some()
    }

    /// Use this key, unless another engine is in use by now.
    pub fn set_key(&self, address: &str, key: &str) {
        let mut target = self.target();
        if target.address == address {
            target.key = Some(key.to_string());
        }
    }

    /// Accept another certificate of the engine in use.
    pub fn accept_certificate(&self, fingerprint: Option<&str>) -> Result<(), String> {
        let mut target = self.target();
        *target = Target::new(&target.address, fingerprint, target.key.clone())?;
        Ok(())
    }

    /// Whether the engine answers `/health` with success.
    pub async fn is_healthy(&self, timeout: Duration) -> bool {
        self.own_request(reqwest::Method::GET, "/health", timeout)
            .await
            .is_ok_and(|res| res.status().is_success())
    }

    /// A request of the app itself to the engine in use.
    pub async fn own_request(
        &self,
        method: reqwest::Method,
        path: &str,
        timeout: Duration,
    ) -> Result<reqwest::Response, String> {
        let target = self.target().clone();
        target.request(method, path, timeout).await
    }

    /// Send a request of the page. Returns when the engine has answered; the body
    /// goes to `chunks` as raw messages, and `{"error": null | string}` ends it.
    pub async fn start(
        self: &Arc<Self>,
        request: PageRequest,
        chunks: Channel,
    ) -> Result<ResponseHead, String> {
        let id = chunks.id();
        let (entry, mut cancelled) = oneshot::channel();
        self.running().insert(id, entry);

        let sent = tokio::select! {
            _ = &mut cancelled => Err("cancelled".to_string()),
            sent = self.send(request) => sent,
        };
        let mut response = match sent {
            Ok(response) => response,
            Err(e) => {
                self.cancel(id);
                return Err(e);
            }
        };
        let head = ResponseHead {
            status: response.status().as_u16(),
            headers: response
                .headers()
                .iter()
                .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.into())))
                .collect(),
        };

        let client = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            tokio::select! {
                _ = cancelled => {}
                end = relay(&mut response, &chunks) => {
                    let end = json!({ "error": end.err() }).to_string();
                    // Fails only if the page is gone.
                    let _ = chunks.send(InvokeResponseBody::Json(end));
                }
            }
            client.cancel(id);
        });
        Ok(head)
    }

    /// Close the connection of a request of the page. Does nothing if it is over.
    pub fn cancel(&self, id: u32) {
        self.running().remove(&id);
    }

    /// The page that asked is gone.
    pub fn cancel_all(&self) {
        self.running().clear();
    }

    async fn send(&self, request: PageRequest) -> Result<reqwest::Response, String> {
        let Target { address, key, http } = self.target().clone();
        // Sent just before the user switched: it must not reach the other engine.
        if request.engine != address {
            return Err("another engine is in use now".into());
        }
        let method = reqwest::Method::from_bytes(request.method.as_bytes())
            .map_err(|_| format!("not an HTTP method: {}", request.method))?;
        let mut out = http.request(method, url(&address, &request.path)?);
        for (name, value) in request.headers {
            out = out.header(name, value);
        }
        if let Some(key) = request.key.or(key) {
            out = out.bearer_auth(key);
        }
        if let Some(body) = request.body {
            out = out.body(body);
        }
        out.send().await.map_err(|e| describe(&e))
    }

    fn target(&self) -> MutexGuard<'_, Target> {
        self.target.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn running(&self) -> MutexGuard<'_, HashMap<u32, oneshot::Sender<()>>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The address ends before the path starts, so a path with a leading slash cannot change the host.
fn url(address: &str, path: &str) -> Result<String, String> {
    if !path.starts_with('/') {
        return Err(format!("not a path: {path}"));
    }
    Ok(format!("{address}{path}"))
}

async fn relay(response: &mut reqwest::Response, chunks: &Channel) -> Result<(), String> {
    while let Some(chunk) = response.chunk().await.map_err(|e| describe(&e))? {
        chunks
            .send(InvokeResponseBody::Raw(chunk.to_vec()))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The error with its causes. `reqwest` alone says only "error sending request".
fn describe(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(e) = cause {
        text = format!("{text}: {e}");
        cause = e.source();
    }
    text
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;

    const PATIENCE: Duration = Duration::from_secs(10);

    pub(crate) fn target(address: &str) -> Target {
        Target::new(address, None, None).unwrap()
    }

    /// A listener and a client for it.
    pub(crate) async fn engine() -> (TcpListener, Arc<EngineClient>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        (listener, Arc::new(EngineClient::new(target(&address))))
    }

    /// Accept one request and return it as text. Requests of these tests fit into the head.
    async fn accept(listener: &TcpListener) -> (TcpStream, String) {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
        }
        (stream, String::from_utf8(request).unwrap())
    }

    pub(crate) async fn answer(listener: &TcpListener, response: &str) -> String {
        let (mut stream, request) = accept(listener).await;
        stream.write_all(response.as_bytes()).await.unwrap();
        request
    }

    pub(crate) fn response(status: &str, body: &str) -> String {
        let length = body.len();
        format!("HTTP/1.1 {status}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}")
    }

    fn get(client: &EngineClient, path: &str) -> PageRequest {
        PageRequest {
            engine: client.address(),
            method: "GET".into(),
            path: path.into(),
            headers: vec![],
            body: None,
            key: None,
        }
    }

    /// A channel, and what arrives at the page's end of it as text.
    fn page() -> (Channel, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let chunks = Channel::new(move |message| {
            let text = match message {
                InvokeResponseBody::Raw(bytes) => String::from_utf8(bytes).unwrap(),
                InvokeResponseBody::Json(json) => json,
            };
            tx.send(text).unwrap();
            Ok(())
        });
        (chunks, rx)
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<String>) -> Option<String> {
        tokio::time::timeout(PATIENCE, rx.recv()).await.unwrap()
    }

    const STREAM_HEAD: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";

    #[tokio::test]
    async fn a_stream_arrives_in_order_and_while_it_is_still_being_written() {
        let (listener, client) = engine().await;
        let (chunks, mut rx) = page();
        let (head, mut stream) =
            tokio::join!(client.start(get(&client, "/events"), chunks), async {
                let (mut stream, _) = accept(&listener).await;
                stream.write_all(STREAM_HEAD.as_bytes()).await.unwrap();
                stream
            });
        let head = head.unwrap();
        assert_eq!(head.status, 200);
        assert!(
            head.headers
                .contains(&("content-type".into(), "text/event-stream".into()))
        );

        for i in 0..50 {
            let event = format!("data: {i}\n\n");
            stream.write_all(event.as_bytes()).await.unwrap();
            // Received before the next one is written.
            assert_eq!(next(&mut rx).await.unwrap(), event);
        }
        drop(stream);
        assert_eq!(next(&mut rx).await.unwrap(), r#"{"error":null}"#);
        assert_eq!(next(&mut rx).await, None);
        assert!(client.running().is_empty());
    }

    #[tokio::test]
    async fn a_connection_lost_in_the_middle_is_an_error_and_not_the_end() {
        let (listener, client) = engine().await;
        let (chunks, mut rx) = page();
        let cut = "HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nonly this";
        let (head, _) = tokio::join!(
            client.start(get(&client, "/"), chunks),
            answer(&listener, cut)
        );
        assert_eq!(head.unwrap().status, 200);
        assert_eq!(next(&mut rx).await.unwrap(), "only this");
        let end = next(&mut rx).await.unwrap();
        assert!(end.starts_with(r#"{"error":""#), "{end}");
    }

    #[tokio::test]
    async fn cancelling_closes_the_connection() {
        let (listener, client) = engine().await;
        let (chunks, mut rx) = page();
        let id = chunks.id();
        let (head, mut stream) =
            tokio::join!(client.start(get(&client, "/events"), chunks), async {
                let (mut stream, _) = accept(&listener).await;
                stream.write_all(STREAM_HEAD.as_bytes()).await.unwrap();
                stream
            });
        head.unwrap();
        client.cancel(id);
        let read = tokio::time::timeout(PATIENCE, stream.read(&mut [0; 1])).await;
        assert_eq!(read.unwrap().unwrap(), 0, "the engine sees the end");
        assert_eq!(next(&mut rx).await, None, "nothing more for the page");
    }

    #[tokio::test]
    async fn a_page_that_is_gone_cancels_a_request_that_has_no_answer_yet() {
        let (listener, client) = engine().await;
        let (chunks, _rx) = page();
        let (result, ()) = tokio::join!(client.start(get(&client, "/slow"), chunks), async {
            let (_stream, _) = accept(&listener).await;
            client.cancel_all();
        });
        assert_eq!(result.unwrap_err(), "cancelled");
    }

    #[tokio::test]
    async fn method_headers_body_and_key_reach_the_engine() {
        let (listener, client) = engine().await;
        let (chunks, _rx) = page();
        client.set_key(&client.address(), "in use");
        let request = PageRequest {
            engine: client.address(),
            method: "POST".into(),
            path: "/lf/model/pull?x=1".into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: Some("{}".into()),
            key: Some("s3cret".into()),
        };
        let ok = "HTTP/1.1 204 No Content\r\n\r\n";
        let (head, sent) = tokio::join!(client.start(request, chunks), answer(&listener, ok));
        assert_eq!(head.unwrap().status, 204);
        assert!(sent.starts_with("POST /lf/model/pull?x=1 HTTP/1.1\r\n"));
        for line in [
            "content-type: application/json",
            "content-length: 2",
            "authorization: Bearer s3cret",
        ] {
            assert!(
                sent.contains(&format!("\r\n{line}\r\n")),
                "{line} in {sent}"
            );
        }
    }

    #[tokio::test]
    async fn a_refusal_reaches_the_page_with_its_explanation() {
        let (listener, client) = engine().await;
        let (chunks, mut rx) = page();
        let refusal = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 6\r\n\r\nno key";
        let (head, _) = tokio::join!(
            client.start(get(&client, "/"), chunks),
            answer(&listener, refusal)
        );
        assert_eq!(head.unwrap().status, 401);
        assert_eq!(next(&mut rx).await.unwrap(), "no key");
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let (listener, client) = engine().await;
        let (elsewhere, _) = engine().await;
        let (chunks, _rx) = page();
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{}/\r\ncontent-length: 0\r\n\r\n",
            elsewhere.local_addr().unwrap()
        );
        let (head, _) = tokio::join!(
            client.start(get(&client, "/"), chunks),
            answer(&listener, &redirect)
        );
        assert_eq!(head.unwrap().status, 307);
        let visit = tokio::time::timeout(Duration::from_millis(100), elsewhere.accept()).await;
        assert!(visit.is_err());
    }

    #[test]
    fn a_path_cannot_name_another_host() {
        let address = "http://engine:11430";
        for path in ["http://evil/", "evil", "", "@evil/", ".evil/", ":80/"] {
            assert!(url(address, path).is_err(), "{path}");
        }
        for path in ["//evil/", "/\\evil/", "/@evil/", "/lf/status"] {
            let url = reqwest::Url::parse(&url(address, path).unwrap()).unwrap();
            assert_eq!((url.host_str(), url.port()), (Some("engine"), Some(11430)));
        }
    }

    #[tokio::test]
    async fn an_unreachable_engine_is_an_error_that_names_the_cause() {
        let (listener, client) = engine().await;
        drop(listener);
        let (chunks, _rx) = page();
        let error = client.start(get(&client, "/"), chunks).await.unwrap_err();
        assert!(error.matches(": ").count() >= 2, "{error}");
        assert!(client.running().is_empty());
        assert!(!client.is_healthy(PATIENCE).await);
    }

    #[tokio::test]
    async fn requests_carry_the_key_in_use() {
        let (listener, client) = engine().await;
        let ok = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let (healthy, sent) = tokio::join!(client.is_healthy(PATIENCE), answer(&listener, ok));
        assert!(healthy && !sent.contains("authorization"));
        client.set_key("http://elsewhere", "wrong");
        assert!(!client.has_key());
        client.set_key(&client.address(), "s3cret");
        let (_, own) = tokio::join!(client.is_healthy(PATIENCE), answer(&listener, ok));
        let (chunks, _rx) = page();
        let request = client.start(get(&client, "/"), chunks);
        let (_, of_page) = tokio::join!(request, answer(&listener, ok));
        for sent in [own, of_page] {
            assert!(sent.contains("authorization: Bearer s3cret"), "{sent}");
        }
    }

    #[tokio::test]
    async fn after_a_switch_the_old_page_reaches_neither_engine() {
        let (old, client) = engine().await;
        let (new, other) = engine().await;
        client.set_key(&client.address(), "key of the old one");
        let (chunks, _rx) = page();
        let late = get(&client, "/lf/model/unload");
        let waiting = client.start(get(&client, "/slow"), chunks);
        let (waiting, ()) = tokio::join!(waiting, async {
            let (_stream, _) = accept(&old).await;
            client.connect(target(&other.address()));
        });
        assert_eq!(waiting.unwrap_err(), "cancelled");
        assert!(!client.has_key(), "the key stays with its engine");
        let (chunks, _rx) = page();
        let refused = client.start(late, chunks).await.unwrap_err();
        assert_eq!(refused, "another engine is in use now");
        let visit = tokio::time::timeout(Duration::from_millis(100), new.accept()).await;
        assert!(visit.is_err());
    }
}
