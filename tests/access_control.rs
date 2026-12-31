//! Who may call which route, through the full router: authorization tiers,
//! web pages of other origins, unknown host names, and the settings that
//! `/lf/config` hides or refuses to change. No engine is started.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, Response, StatusCode, header};
use serde_json::{Value, json};
use tokio::sync::{RwLock, broadcast, mpsc};
use tower::ServiceExt;

use lmforge::config::LmForgeConfig;
use lmforge::engine::adapter::EngineAdapterInstance;
use lmforge::engine::adapters::llamacpp::LlamacppAdapter;
use lmforge::engine::manager::{EngineMetrics, EngineState, EngineStatus, ManagerCommand};
use lmforge::engine::registry::EngineConfig;
use lmforge::server::AppState;
use lmforge::server::auth::{AuthPolicy, Keys};
use lmforge::server::concurrency::ConcurrencyLimit;

const KEY: &str = "s3cret-key";
const ADMIN_KEY: &str = "s3cret-admin-key";
const LOOPBACK: &str = "127.0.0.1";
const LAN: &str = "192.168.1.42";
const EVIL: &str = "https://evil.example";

/// Where settings would go if the daemon forgot which config file it loaded.
/// Points the process's default paths at a temp dir, so that such a bug can
/// never write to the real `~/.lmforge` of whoever runs the tests.
fn default_dir() -> &'static Path {
    static DIR: std::sync::LazyLock<tempfile::TempDir> = std::sync::LazyLock::new(|| {
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: every test goes through `daemon()`, which gets here before
        // anything in this process reads the environment.
        unsafe {
            std::env::set_var("LMFORGE_CONFIG", dir.path().join("config.toml"));
            std::env::set_var("LMFORGE_DATA_DIR", dir.path());
            std::env::remove_var("LMFORGE_MODELS_DIR");
        }
        dir
    });
    DIR.path()
}

struct Daemon {
    router: axum::Router,
    dir: tempfile::TempDir,
}

/// A daemon with the default settings and an API key, writing its config into
/// a temp dir.
fn daemon() -> Daemon {
    daemon_with(&format!("api_key = \"{KEY}\"\n"))
}

/// `settings`: the content of its config file.
fn daemon_with(settings: &str) -> Daemon {
    default_dir();
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    std::fs::write(&config_path, settings).unwrap();
    let cli = <lmforge::cli::Cli as clap::Parser>::parse_from([
        "lmforge",
        "--config",
        config_path.to_str().unwrap(),
        "--data-dir",
        dir.path().to_str().unwrap(),
        "init",
    ]);
    let config = lmforge::config::load(&cli).unwrap();
    let keys = Keys::new(config.api_key.clone(), config.admin_key.clone());
    let policy = Arc::new(AuthPolicy::from_config(keys, &config));
    let state = app_state(dir.path(), config);
    let router =
        lmforge::server::build_router(state, policy, ConcurrencyLimit::new(0, 0), 1024 * 1024);
    Daemon { router, dir }
}

fn app_state(data_dir: &Path, config: LmForgeConfig) -> AppState {
    // Nobody receives manager commands: handlers that reach the manager fail
    // with a 5xx, which these tests only need to tell apart from a refusal.
    let (command_tx, mut commands) = mpsc::channel(1);
    tokio::spawn(async move {
        while let Some(command) = commands.recv().await {
            if let ManagerCommand::UnloadModel(_, done) = command {
                let _ = done.send(());
            }
        }
    });
    let (status_tx, _) = broadcast::channel(1);
    AppState {
        engine_state: Arc::new(RwLock::new(EngineState {
            overall_status: EngineStatus::Ready,
            engine_id: "llamacpp".to_string(),
            engine_version: "test".to_string(),
            running_models: Default::default(),
            metrics: EngineMetrics::default(),
            last_errors: Default::default(),
            dismissed_errors: Default::default(),
        })),
        engine_config: EngineConfig::default(),
        residency_kind: lmforge::engine::ResidencyKind::ProcessPool,
        adapter: Arc::new(EngineAdapterInstance::Llamacpp(LlamacppAdapter::default())),
        data_dir: data_dir.to_path_buf(),
        models_dir: data_dir.join("models"),
        memory_limits: config.resources.memory_limits().unwrap(),
        api_key_set: config.api_key.is_some(),
        admin_key_set: config.admin_key.is_some(),
        bind_address: "127.0.0.1".to_string(),
        config: Arc::new(RwLock::new(config)),
        command_tx,
        status_tx,
        pull_in_flight: Arc::new(AtomicBool::new(false)),
        active_pull: Arc::new(RwLock::new(None)),
        migration_status: Arc::new(RwLock::new(None)),
        migration_cancel: Arc::new(AtomicBool::new(false)),
    }
}

impl Daemon {
    async fn send(
        &self,
        ip: &str,
        method: Method,
        path: &str,
        headers: &[(header::HeaderName, &str)],
        body: impl Into<Body>,
    ) -> Response<Body> {
        let mut request = Request::builder().method(method).uri(path);
        if !headers.iter().any(|(name, _)| name == header::HOST) {
            request = request.header(header::HOST, "localhost:11430");
        }
        for (name, value) in headers {
            request = request.header(name, *value);
        }
        let mut request = request.body(body.into()).unwrap();
        let client: SocketAddr = format!("{ip}:50000").parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(client));
        self.router.clone().oneshot(request).await.unwrap()
    }

    async fn get(&self, ip: &str, path: &str) -> Response<Body> {
        self.send(ip, Method::GET, path, &[], Body::empty()).await
    }

    async fn post(&self, ip: &str, path: &str, body: Value) -> Response<Body> {
        self.send(ip, Method::POST, path, &[], body.to_string())
            .await
    }

    fn saved_config(&self) -> LmForgeConfig {
        lmforge::config::global::load(&self.dir.path().join("config.toml")).unwrap()
    }
}

async fn json_body(response: Response<Body>) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn assert_refused(response: Response<Body>, status: StatusCode, code: &str) {
    assert_eq!(response.status(), status);
    assert_eq!(json_body(response).await["error"]["code"], code);
}

// ── Tiers ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn lan_client_may_run_models_and_read_state_without_key() {
    let daemon = daemon();
    for path in ["/v1/models", "/lf/status", "/lf/config", "/api/tags"] {
        let status = daemon.get(LAN, path).await.status();
        assert_eq!(status, StatusCode::OK, "{path}");
    }
    let chat = daemon
        .post(LAN, "/v1/chat/completions", json!({ "model": "m" }))
        .await;
    assert!(!is_refusal(chat.status()), "{}", chat.status());
}

fn is_refusal(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

#[tokio::test]
async fn lan_client_needs_key_for_management() {
    let daemon = daemon();
    let requests = [
        (Method::POST, "/lf/config"),
        (Method::POST, "/lf/model/pull"),
        (Method::POST, "/lf/model/switch"),
        (Method::DELETE, "/lf/model/delete/some-model"),
        (Method::GET, "/lf/logs/list"),
    ];
    let bearer = format!("Bearer {KEY}");
    let key_header = [(header::AUTHORIZATION, bearer.as_str())];
    for (method, path) in requests {
        let send = |ip, headers| daemon.send(ip, method.clone(), path, headers, "{}");
        assert_refused(
            send(LAN, &[]).await,
            StatusCode::UNAUTHORIZED,
            "management_key_required",
        )
        .await;
        let with_key = send(LAN, &key_header).await;
        assert!(!is_refusal(with_key.status()), "{path} with key");
        assert!(!is_refusal(send(LOOPBACK, &[]).await.status()), "{path}");
    }
}

/// Every route that changes the daemon or reads its logs, and one that does not exist.
const MANAGEMENT: &[(Method, &str)] = &[
    (Method::POST, "/lf/config"),
    (Method::POST, "/lf/model/pull"),
    (Method::POST, "/lf/model/switch"),
    (Method::POST, "/lf/model/unload"),
    (Method::DELETE, "/lf/model/delete/some-model"),
    (Method::POST, "/lf/storage/apply"),
    (Method::POST, "/lf/migration/cancel"),
    (Method::POST, "/lf/migration/retry"),
    (Method::POST, "/lf/errors/dismiss"),
    (Method::GET, "/lf/logs/list"),
    (Method::GET, "/lf/logs/tail"),
    (Method::GET, "/lf/logs/stream"),
    (Method::GET, "/lf/unknown"),
];

fn both_keys(more: &str) -> String {
    format!("api_key = \"{KEY}\"\nadmin_key = \"{ADMIN_KEY}\"\n{more}")
}

#[tokio::test]
async fn api_key_cannot_manage_when_an_admin_key_is_set() {
    let open = daemon_with(&both_keys(""));
    let closed = daemon_with(&both_keys("trusted_networks = []\n"));
    let api = format!("Bearer {KEY}");
    let admin = format!("Bearer {ADMIN_KEY}");
    for (daemon, ip) in [(&open, LAN), (&open, "8.8.8.8"), (&closed, LOOPBACK)] {
        for (method, path) in MANAGEMENT {
            let send = |key| {
                let headers = [(header::AUTHORIZATION, key)];
                async move { daemon.send(ip, method.clone(), path, &headers, "{}").await }
            };
            assert_refused(
                send(&api).await,
                StatusCode::FORBIDDEN,
                "admin_key_required",
            )
            .await;
            let accepted = send(&admin).await.status();
            assert!(!is_refusal(accepted), "{ip} {method} {path}: {accepted}");
        }
        for key in [&api, &admin] {
            let headers = [(header::AUTHORIZATION, key.as_str())];
            let response = daemon
                .send(ip, Method::GET, "/lf/status", &headers, "")
                .await;
            assert_eq!(response.status(), StatusCode::OK, "{ip}");
        }
    }
}

// ── Through a proxy ──────────────────────────────────────────────────────────

/// What Caddy sends, with the client's address made up to look local.
const PROXIED: (header::HeaderName, &str) = (
    header::HeaderName::from_static("x-forwarded-for"),
    "127.0.0.1",
);

#[tokio::test]
async fn a_proxy_on_the_same_machine_opens_nothing_without_a_key() {
    let daemon = daemon();
    let reading = ["/v1/models", "/lf/status", "/lf/config", "/api/tags"];
    let requests = reading
        .iter()
        .map(|path| (Method::GET, *path))
        .chain(MANAGEMENT.iter().cloned());
    for (method, path) in requests {
        for ip in [LOOPBACK, LAN] {
            let response = daemon
                .send(ip, method.clone(), path, &[PROXIED], "{}")
                .await;
            assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
            assert_refused(
                response,
                StatusCode::UNAUTHORIZED,
                "missing_or_invalid_api_key",
            )
            .await;
        }
    }
    for path in ["/health", "/metrics"] {
        let response = daemon
            .send(LOOPBACK, Method::GET, path, &[PROXIED], "")
            .await;
        assert!(!is_refusal(response.status()), "{path}");
    }
}

#[tokio::test]
async fn the_key_works_through_a_proxy() {
    let daemon = daemon();
    let bearer = format!("Bearer {KEY}");
    let headers = [
        PROXIED,
        (header::AUTHORIZATION, bearer.as_str()),
        (header::HOST, "engine.example.com"),
    ];
    for (method, path) in [
        (Method::GET, "/v1/models"),
        (Method::GET, "/lf/status"),
        (Method::GET, "/lf/logs/list"),
    ] {
        let response = daemon.send(LOOPBACK, method, path, &headers, "").await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

/// Only refusals are sent, see below.
#[tokio::test]
async fn shutdown_is_refused_through_a_proxy_even_with_the_key() {
    let bearer = format!("Bearer {KEY}");
    let with_key = [PROXIED, (header::AUTHORIZATION, bearer.as_str())];
    for headers in [&[PROXIED][..], &with_key[..]] {
        let response = daemon()
            .send(LOOPBACK, Method::POST, "/lf/shutdown", headers, "")
            .await;
        assert_refused(response, StatusCode::FORBIDDEN, "loopback_only").await;
    }
}

// ── Stopping the daemon ──────────────────────────────────────────────────────

/// Only the refusal is sent, see below.
#[tokio::test]
async fn shutdown_needs_the_admin_key_on_a_closed_daemon() {
    let daemon = daemon_with(&both_keys("trusted_networks = []\n"));
    let bearer = format!("Bearer {KEY}");
    let headers = [(header::AUTHORIZATION, bearer.as_str())];
    let response = daemon
        .send(LOOPBACK, Method::POST, "/lf/shutdown", &headers, "")
        .await;
    assert_refused(response, StatusCode::FORBIDDEN, "admin_key_required").await;
}

/// Only refusals are sent: an accepted shutdown would end the test process.
#[tokio::test]
async fn shutdown_is_refused_to_other_machines_even_with_the_key() {
    let bearer = format!("Bearer {KEY}");
    for headers in [&[][..], &[(header::AUTHORIZATION, bearer.as_str())][..]] {
        assert_refused(
            daemon()
                .send(LAN, Method::POST, "/lf/shutdown", headers, "")
                .await,
            StatusCode::FORBIDDEN,
            "loopback_only",
        )
        .await;
    }
}

#[tokio::test]
async fn unregistered_paths_and_methods_need_management_access() {
    let daemon = daemon();
    for (method, path) in [
        (Method::GET, "/lf/unknown"),
        (Method::PUT, "/lf/config"),
        (Method::GET, "/lf/model/pull"),
    ] {
        let response = daemon.send(LAN, method, path, &[], "").await;
        assert_refused(
            response,
            StatusCode::UNAUTHORIZED,
            "management_key_required",
        )
        .await;
    }
}

#[tokio::test]
async fn health_and_metrics_stay_open_to_everyone() {
    let daemon = daemon();
    let probe = [(header::HOST, "lb.example")];
    for path in ["/health", "/metrics"] {
        let response = daemon.send("8.8.8.8", Method::GET, path, &probe, "").await;
        assert!(!is_refusal(response.status()), "{path}");
    }
}

// ── Web pages ────────────────────────────────────────────────────────────────

/// A "simple" request: the browser sends it without asking first.
#[tokio::test]
async fn text_plain_post_from_a_foreign_page_is_refused_and_changes_nothing() {
    let daemon = daemon();
    let headers = [(header::ORIGIN, EVIL), (header::CONTENT_TYPE, "text/plain")];
    let body = json!({ "unsafe_disable_auth": true }).to_string();
    let response = daemon
        .send(LOOPBACK, Method::POST, "/lf/config", &headers, body)
        .await;
    assert_refused(response, StatusCode::FORBIDDEN, "origin_not_allowed").await;
    assert!(!daemon.saved_config().unsafe_disable_auth);
}

#[tokio::test]
async fn only_known_pages_may_read_responses() {
    let daemon = daemon();
    let get = |origin| {
        let headers = [(header::ORIGIN, origin)];
        let daemon = &daemon;
        async move {
            daemon
                .send(LOOPBACK, Method::GET, "/lf/config", &headers, "")
                .await
        }
    };
    for origin in [
        "tauri://localhost",
        "http://tauri.localhost",
        "http://127.0.0.1:11430",
    ] {
        let response = get(origin).await;
        assert_eq!(response.status(), StatusCode::OK, "{origin}");
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            origin
        );
    }
    let response = get(EVIL).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        !response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
}

#[tokio::test]
async fn preflight_answers_only_known_pages_and_allows_the_key_header() {
    let daemon = daemon();
    let preflight = |origin| {
        let headers = [
            (header::ORIGIN, origin),
            (header::ACCESS_CONTROL_REQUEST_METHOD, "DELETE"),
            (header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization"),
        ];
        let daemon = &daemon;
        async move {
            let path = "/lf/model/delete/m";
            daemon
                .send(LOOPBACK, Method::OPTIONS, path, &headers, "")
                .await
        }
    };
    let app = preflight("tauri://localhost").await;
    assert_eq!(app.status(), StatusCode::OK);
    let headers = app.headers();
    assert_eq!(
        headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "tauri://localhost"
    );
    assert_eq!(
        headers[header::ACCESS_CONTROL_ALLOW_HEADERS],
        "authorization"
    );
    let methods = headers[header::ACCESS_CONTROL_ALLOW_METHODS].to_str();
    assert!(methods.unwrap().contains("DELETE"));
    let foreign = preflight(EVIL).await;
    assert!(
        !foreign
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
}

/// DNS rebinding: the page's own domain points at the daemon, so its GET is
/// same-origin and carries no Origin.
#[tokio::test]
async fn a_rebound_domain_cannot_read_anything_without_the_key() {
    let daemon = daemon();
    let rebound = (header::HOST, "evil.example:11430");
    for path in ["/lf/config", "/lf/status", "/v1/models", "/lf/logs/list"] {
        let response = daemon
            .send(
                LOOPBACK,
                Method::GET,
                path,
                std::slice::from_ref(&rebound),
                "",
            )
            .await;
        assert_refused(response, StatusCode::FORBIDDEN, "host_not_allowed").await;
    }
    let bearer = format!("Bearer {KEY}");
    let with_key = [rebound, (header::AUTHORIZATION, bearer.as_str())];
    let response = daemon
        .send(LOOPBACK, Method::GET, "/v1/models", &with_key, "")
        .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn containers_reach_the_api_by_their_usual_host_names() {
    let daemon = daemon();
    for host in ["host.docker.internal:11430", "lmforge:11430"] {
        let headers = [(header::HOST, host)];
        let response = daemon
            .send("172.18.0.5", Method::GET, "/v1/models", &headers, "")
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{host}");
    }
}

// ── /lf/config ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn config_get_never_returns_a_key() {
    let daemon = daemon_with(&both_keys(""));
    let bearer = format!("Bearer {KEY}");
    let headers = [(header::AUTHORIZATION, bearer.as_str())];
    let response = daemon
        .send(LOOPBACK, Method::GET, "/lf/config", &headers, "")
        .await;
    let config = json_body(response).await;
    assert_eq!(config["api_key"], Value::Null);
    assert_eq!(config["api_key_set"], true);
    assert_eq!(config["admin_key"], Value::Null);
    assert_eq!(config["admin_key_set"], true);
    for key in [KEY, ADMIN_KEY] {
        assert!(!config.to_string().contains(key));
    }
    let config = json_body(self::daemon().get(LOOPBACK, "/lf/config").await).await;
    assert_eq!(config["admin_key_set"], false);
}

/// What the settings page does: read, change one setting, write everything.
#[tokio::test]
async fn config_round_trip_changes_the_setting_and_keeps_the_keys() {
    let daemon = daemon_with(&both_keys(""));
    let mut config = json_body(daemon.get(LOOPBACK, "/lf/config").await).await;
    config["orchestrator"]["keep_alive"] = json!("30m");
    let response = daemon.post(LOOPBACK, "/lf/config", config).await;
    let status = response.status();
    assert_eq!(status, StatusCode::OK, "{}", json_body(response).await);
    let saved = daemon.saved_config();
    assert_eq!(saved.orchestrator.keep_alive, "30m");
    assert_eq!(saved.api_key.as_deref(), Some(KEY));
    assert_eq!(saved.admin_key.as_deref(), Some(ADMIN_KEY));
    let stray_files = std::fs::read_dir(default_dir()).unwrap();
    assert_eq!(stray_files.count(), 0, "saved outside the loaded config");
    assert_eq!(
        saved.trusted_networks,
        LmForgeConfig::default().trusted_networks
    );
}

#[tokio::test]
async fn config_post_cannot_change_who_may_call_the_daemon() {
    let daemon = daemon();
    for (setting, value) in [
        ("api_key", json!("mine now")),
        ("admin_key", json!("mine now")),
        ("trusted_networks", json!(["0.0.0.0/0"])),
        ("management_networks", json!(["0.0.0.0/0"])),
        ("unsafe_disable_auth", json!(true)),
        ("bind_address", json!("0.0.0.0")),
        ("cors_allowed_origins", json!([EVIL])),
        ("allowed_hosts", json!(["evil.example"])),
        ("data_dir", json!("/elsewhere")),
    ] {
        let before = std::fs::read_to_string(daemon.dir.path().join("config.toml")).unwrap();
        let mut config = json_body(daemon.get(LOOPBACK, "/lf/config").await).await;
        config[setting] = value;
        let response = daemon.post(LOOPBACK, "/lf/config", config).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{setting}");
        let error = json_body(response).await;
        assert_eq!(error["error"]["code"], "auth_settings_read_only");
        assert_eq!(error["error"]["param"], setting);
        let after = std::fs::read_to_string(daemon.dir.path().join("config.toml")).unwrap();
        assert_eq!(before, after, "{setting}");
    }
}

#[tokio::test]
async fn malformed_config_is_a_400() {
    let daemon = daemon();
    for body in ["not json", "[]", r#"{"port":"x"}"#] {
        let response = daemon
            .send(LOOPBACK, Method::POST, "/lf/config", &[], body)
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
    }
}

/// Saved, it would keep the daemon from starting again.
#[tokio::test]
async fn a_memory_limit_of_zero_is_a_400_and_is_not_saved() {
    let daemon = daemon();
    let mut config = json_body(daemon.get(LOOPBACK, "/lf/config").await).await;
    config["resources"]["max_gpu_memory_gb"] = json!(0.0);
    let response = daemon.post(LOOPBACK, "/lf/config", config.clone()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = json_body(response).await;
    assert!(error.to_string().contains("max_gpu_memory_gb"), "{error}");
    assert_eq!(daemon.saved_config().resources.max_gpu_memory_gb, None);

    config["resources"]["max_gpu_memory_gb"] = json!(8.0);
    let response = daemon.post(LOOPBACK, "/lf/config", config).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(daemon.saved_config().resources.max_gpu_memory_gb, Some(8.0));
}

/// The engine gets the limits at its start.
#[tokio::test]
async fn a_changed_memory_limit_waits_for_a_restart() {
    let daemon = daemon();
    let save = async |name: &str, limit: Value| {
        let mut config = json_body(daemon.get(LOOPBACK, "/lf/config").await).await;
        config["resources"][name] = limit;
        let response = daemon.post(LOOPBACK, "/lf/config", config).await;
        let answer = json_body(response).await["restart_required"].clone();
        let later = json_body(daemon.get(LOOPBACK, "/lf/config").await).await;
        assert_eq!(later["restart_required"], answer, "{name}");
        answer
    };
    for name in ["max_gpu_memory_gb", "max_system_memory_gb"] {
        assert_eq!(save(name, json!(11.1)).await, true, "{name} set");
        assert_eq!(save(name, Value::Null).await, false, "{name} as before");
    }
    save("max_gpu_memory_gb", json!(11.1)).await;
    let file = std::fs::read_to_string(daemon.dir.path().join("config.toml")).unwrap();
    assert!(file.contains("max_gpu_memory_gb = 11.1\n"), "{file}");
}

// ── /lf/model/delete ─────────────────────────────────────────────────────────

/// The quantizations of one GGUF repo are in one folder.
#[tokio::test]
async fn deleting_a_model_keeps_files_that_another_one_uses() {
    let daemon = daemon();
    let folder = daemon.dir.path().join("models").join("m-gguf");
    std::fs::create_dir_all(&folder).unwrap();
    let entry = |id: &str| {
        json!({
            "id": id, "path": "m-gguf", "format": "gguf", "engine": "gguf", "hf_repo": null,
            "size_bytes": 1, "added_at": "",
            "capabilities": { "chat": true, "embeddings": false, "thinking": false }
        })
    };
    let index = json!({ "schema_version": 2, "models": [entry("m:4bit"), entry("m:8bit")] });
    std::fs::write(daemon.dir.path().join("models.json"), index.to_string()).unwrap();

    for (path, status, files_stay) in [
        ("/lf/model/delete/m:4bit", "removed_from_index", true),
        ("/lf/model/delete/m:8bit", "deleted", false),
    ] {
        let response = daemon.send(LOOPBACK, Method::DELETE, path, &[], "").await;
        let body = json_body(response).await;
        assert_eq!(body["status"], status, "{body}");
        assert_eq!(folder.exists(), files_stay, "{path}");
    }
}
