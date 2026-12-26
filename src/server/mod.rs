pub mod auth;
pub mod catalog;
pub mod concurrency;
pub mod health;
pub mod image_preflight;
pub mod logs_api;
pub mod metrics;
pub mod metrics_api;
pub mod native;
pub mod ollama;
pub mod openai;
pub mod origin;
pub mod proxy;
pub mod rerank;
pub mod responses;
pub mod sysinfo;
pub mod thinking;

use axum::{
    Router,
    body::Body,
    response::Response,
    routing::{delete, get, post},
};
use futures::StreamExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::engine::adapter::EngineAdapterInstance;
use crate::engine::manager::{EngineState, ManagerCommand, ModelHandle};
use crate::engine::registry::EngineConfig;

/// RAII marker that a request is actively using a model. While alive it keeps the
/// slot's in-flight count above zero so the orchestrator will not evict the model
/// mid-request. The count is incremented by the orchestrator when the model is
/// ensured `for_request`; this guard performs the matching decrement on drop —
/// including when a streaming response body is dropped (client disconnect) — via
/// [`attach_inflight_guard`].
pub struct InflightGuard {
    port: u16,
    inflight: Arc<AtomicU32>,
}

impl InflightGuard {
    /// Engine port to proxy this request to.
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.inflight.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Keep an [`InflightGuard`] alive for the entire lifetime of a response body.
///
/// Streaming responses outlive the handler function, so the guard must ride along
/// with the body and only release (decrement the model's in-flight count) when the
/// stream finishes or is dropped (e.g. the client disconnects mid-generation).
/// Buffered responses are wrapped uniformly — harmless, the guard simply drops a
/// moment later once the single chunk is consumed.
pub fn attach_inflight_guard(resp: Response, guard: InflightGuard) -> Response {
    let (parts, body) = resp.into_parts();
    let guarded = body.into_data_stream().map(move |chunk| {
        // `guard` is moved into this closure; it drops with the stream.
        let _keep = &guard;
        chunk
    });
    Response::from_parts(parts, Body::from_stream(guarded))
}

/// Shared application state passed to all handlers
#[derive(Clone)]
pub struct AppState {
    pub engine_state: Arc<RwLock<EngineState>>,
    pub engine_config: EngineConfig,
    /// Residency strategy active for this engine instance. Used by handlers
    /// to tailor messages (e.g. advisory vs hard unload).
    pub residency_kind: crate::engine::ResidencyKind,
    /// Shared adapter — used by model_pull to attempt engine-native downloads.
    pub adapter: Arc<EngineAdapterInstance>,
    pub data_dir: std::path::PathBuf,
    /// Model weights directory. Defaults to `{data_dir}/models` but can be
    /// relocated (config/env/CLI) — e.g. a shared virtio-fs volume. Captured at
    /// daemon start; changing it via the config API requires a restart.
    pub models_dir: std::path::PathBuf,
    pub api_key: Option<String>,
    pub bind_address: String,
    pub config: Arc<RwLock<crate::config::LmForgeConfig>>,
    pub command_tx: tokio::sync::mpsc::Sender<ManagerCommand>,
    /// Broadcast channel — subscribers receive a full `EngineState` snapshot on every state change.
    /// The tray icon (in-process) subscribes via `status_tx.subscribe()`.
    /// The SSE endpoint `/lf/status/stream` also subscribes for external consumers.
    pub status_tx: tokio::sync::broadcast::Sender<EngineState>,
    /// Optional Tauri AppHandle — `Some` when running embedded inside the Tauri UI process.
    /// Used to emit `"lf:status"` events directly to the Svelte frontend (zero HTTP).
    /// `None` when LMForge runs as a standalone CLI daemon.
    #[cfg(feature = "tauri-embed")]
    pub app_handle: Option<tauri::AppHandle>,

    /// True while a model pull is in-flight. `POST /lf/storage/apply` checks
    /// this before proceeding to avoid partial-write races during an active download.
    /// Set via compare-and-swap in `model_pull`; cleared when the pull task completes.
    pub pull_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,

    /// Snapshot of the currently in-flight model pull, surfaced in `GET /lf/status`
    /// so any client can observe (and re-attach to) a download regardless of which
    /// component started it. Updated by the pull task from the progress stream
    /// (independent of the SSE client connection); `None` when no pull is active.
    pub active_pull: std::sync::Arc<tokio::sync::RwLock<Option<ActivePull>>>,

    /// Queue-level status of a background models_dir re-pull migration (the
    /// "delete & re-download" path). Surfaced in `GET /lf/status` so the UI can
    /// render a global banner with overall progress. `None` when no migration is
    /// running. Per-model byte progress comes from `active_pull` (the migration
    /// task drives the same `pull_core` path as manual pulls).
    pub migration_status: std::sync::Arc<tokio::sync::RwLock<Option<MigrationStatus>>>,

    /// Cooperative cancel flag for the background migration task. Set by
    /// `POST /lf/migration/cancel`; the task checks it between models and aborts.
    pub migration_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Queue-level status of a background models_dir re-pull migration.
/// Lives in `AppState.migration_status` and is serialised into `GET /lf/status`.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct MigrationStatus {
    /// Total models queued for re-download in this migration.
    pub total: usize,
    /// Models successfully re-downloaded so far.
    pub completed: usize,
    /// Model ids that failed to download (surfaced for manual retry).
    pub failed: Vec<String>,
    /// Model id currently downloading, or `None` between models / when done.
    pub current: Option<String>,
    /// True once the queue is drained (with or without failures).
    pub done: bool,
}

/// A shared, client-independent snapshot of the model pull in progress.
/// Lives in `AppState.active_pull` and is serialised into `GET /lf/status` so the
/// UI can show download progress even after the originating SSE stream is gone.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct ActivePull {
    /// Canonical model id being pulled (resolved shortcut, e.g. `qwen2.5-vl:7b:4bit`).
    pub model: String,
    /// Human-readable current step / filename.
    pub file: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub done: bool,
    pub error: Option<String>,
}

impl AppState {
    /// Fire a state-change notification to all subscribers:
    /// - `status_tx` broadcast channel → tray icon receiver (in-process)
    /// - `app_handle.emit("lf:status")` → Svelte frontend via Tauri IPC (in-process, zero HTTP)
    /// - SSE `/lf/status/stream` clients also receive via their `broadcast::Receiver`
    ///
    /// This is the single send site for all status updates. Call it after any mutation
    /// to `engine_state`.
    pub fn notify_state(&self, snapshot: EngineState) {
        // Broadcast to tray + SSE subscribers. Ignore errors — lagged receivers are fine,
        // they'll catch up on next change. SendError means no subscribers, also fine.
        let _ = self.status_tx.send(snapshot.clone());

        // Emit to the embedded Tauri frontend (no-op when running headless).
        #[cfg(feature = "tauri-embed")]
        if let Some(handle) = &self.app_handle {
            let _ = handle.emit("lf:status", &snapshot);
        }
    }

    /// Ensure a model is loaded for a *preload* (no request will immediately
    /// follow, e.g. `/lf/model/switch`). Does not touch the in-flight count.
    //
    // result_large_err (new in the 2026-09 stable clippy): the Err variant is a
    // full axum `Response` — the standard axum "return the error response
    // directly" pattern used by every handler in this crate. Boxing it would
    // ripple through all `?` call sites for zero practical benefit: these are
    // cold paths (model load / preload), not per-token hot paths.
    #[allow(clippy::result_large_err)]
    pub async fn ensure_model(
        &self,
        model_id: &str,
        keep_alive: Option<String>,
    ) -> Result<u16, Response> {
        self.ensure_model_inner(model_id, keep_alive, false)
            .await
            .map(|h| h.port)
    }

    /// Ensure a model is loaded to *serve a request*. Returns an [`InflightGuard`]
    /// that holds the model busy (uneviccible) until dropped — attach it to the
    /// response with [`attach_inflight_guard`] so it survives streaming bodies.
    #[allow(clippy::result_large_err)] // see ensure_model — axum Response Err pattern
    pub async fn ensure_model_request(
        &self,
        model_id: &str,
        keep_alive: Option<String>,
    ) -> Result<InflightGuard, Response> {
        let handle = self.ensure_model_inner(model_id, keep_alive, true).await?;
        Ok(InflightGuard {
            port: handle.port,
            inflight: handle.inflight,
        })
    }

    #[allow(clippy::result_large_err)] // see ensure_model — axum Response Err pattern
    async fn ensure_model_inner(
        &self,
        model_id: &str,
        keep_alive: Option<String>,
        for_request: bool,
    ) -> Result<ModelHandle, Response> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let cmd = ManagerCommand::EnsureModel {
            model_id: model_id.to_string(),
            keep_alive_override: keep_alive,
            for_request,
            reply: tx,
        };
        if self.command_tx.send(cmd).await.is_err() {
            return Err(load_error_response(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Orchestrator channel closed",
            ));
        }
        match rx.await {
            Ok(Ok(handle)) => Ok(handle),
            Ok(Err(e)) => Err(load_error_response(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                &format!("Failed to load model: {e}"),
            )),
            Err(_) => Err(load_error_response(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Orchestrator failed to reply",
            )),
        }
    }
}

/// The `keep_alive` of a request: a duration string (`"5m"`) or whole seconds.
/// Any other number is the caller's mistake and gets a 400.
#[allow(clippy::result_large_err)] // see ensure_model — axum Response Err pattern
fn requested_keep_alive(request: &serde_json::Value) -> Result<Option<String>, Response> {
    match request.get("keep_alive") {
        Some(serde_json::Value::String(duration)) => Ok(Some(duration.clone())),
        Some(serde_json::Value::Number(seconds)) => match seconds.as_i64() {
            Some(seconds) => Ok(Some(seconds.to_string())),
            None => Err(invalid_keep_alive_response()),
        },
        _ => Ok(None),
    }
}

fn invalid_keep_alive_response() -> Response {
    let body = serde_json::json!({ "error": {
        "message": "keep_alive must be a duration such as \"5m\" or a whole number of seconds.",
        "type": "invalid_request_error",
        "param": "keep_alive",
        "code": "invalid_keep_alive",
    }});
    axum::http::Response::builder()
        .status(axum::http::StatusCode::BAD_REQUEST)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("static status and header are valid")
}

/// OpenAI-style `{"error":{"message":…}}` body. Built with `serde_json`
/// because load-failure messages carry engine stderr text (quotes,
/// backslashes) that would break a hand-formatted string.
fn load_error_response(status: axum::http::StatusCode, message: &str) -> Response {
    axum::http::Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(
            serde_json::json!({ "error": { "message": message } }).to_string(),
        ))
        .expect("static status and header are valid")
}

/// Build the full axum Router with all routes.
///
/// `auth_policy` is enforced by a middleware layer on every route, according to
/// the tier the route has in [`api_routes`].
///
/// `concurrency` caps in-flight requests; observe `lmforge_requests_total`
/// with `status="503"` to detect saturation.
///
/// `max_body_bytes` overrides axum's 2 MB default request-body cap. VLM
/// payloads with inline base64 images (especially DocIntel-style high-DPI
/// PDF page renders) routinely exceed the default and trip 413s. Sized via
/// `ResourceConfig.max_request_body_mb` (env: `LMFORGE_MAX_BODY_MB`).
pub fn build_router(
    state: AppState,
    auth_policy: Arc<auth::AuthPolicy>,
    concurrency: concurrency::ConcurrencyLimit,
    max_body_bytes: usize,
) -> Router {
    info!(max_body_bytes, "Building API router");

    let ui_dir = resolve_ui_dir();
    if let Some(d) = &ui_dir {
        info!(ui_dir = %d.display(), "Serving dashboard UI at /ui");
        if !is_built_for_ui(d) {
            warn!(
                ui_dir = %d.display(),
                "This dashboard bundle was not built for /ui and will show a blank page; \
                 build it with `npm run build:web`"
            );
        }
    } else {
        info!("No UI build found; /ui route disabled (set LMFORGE_UI_DIR or run from repo root)");
    }

    let mut router = Router::new();
    let mut tiers = auth::RouteTiers::default();
    for route in api_routes() {
        tiers.insert(route.method, route.path, route.tier);
        router = router.route(route.path, route.handler);
    }
    let router = router.with_state(state);

    // Optional static dashboard mount. Only when a real ui/build directory
    // is present (env override, repo-relative path in dev, or copied into
    // the container image at /usr/local/share/lmforge/ui).
    let router = match ui_dir {
        Some(dir) => serve_dashboard(router, &dir),
        None => router,
    };

    router
        // Layer order from inner to outer (last applied = outermost):
        //   1. metrics_layer  — observes status & latency for every authed request
        //   2. concurrency    — gates inflight count, returns 503 when saturated
        //   3. auth_layer     — checks key, networks, Host and Origin before any work happens
        //   4. CORS           — outermost so preflight OPTIONS bypasses everything
        // Concurrency runs after auth (auth=cheap, no point burning a permit
        // on a request that will 401 anyway).
        .layer(axum::middleware::from_fn(metrics::metrics_layer))
        .layer(axum::middleware::from_fn_with_state(
            concurrency,
            concurrency::limit_layer,
        ))
        .layer(axum::middleware::from_fn_with_state(
            auth::AuthState {
                policy: auth_policy.clone(),
                tiers: Arc::new(tiers),
            },
            auth::auth_layer,
        ))
        // Body limit is applied OUTSIDE auth so a hostile client can't burn
        // the daemon's auth path with multi-GB upload attempts. Axum rejects
        // with 413 before the request even reaches our middleware stack.
        .layer(axum::extract::DefaultBodyLimit::max(max_body_bytes))
        .layer(cors_layer(auth_policy))
}

/// Serve the dashboard bundle in `dir` at `/ui`. Paths that are not files are
/// pages of the dashboard, so they get `index.html`.
fn serve_dashboard(router: Router, dir: &std::path::Path) -> Router {
    let files = tower_http::services::ServeDir::new(dir)
        .fallback(tower_http::services::ServeFile::new(dir.join("index.html")));
    let dashboard = Router::new()
        .fallback_service(files)
        .layer(axum::middleware::map_response(protect_dashboard));
    router.nest_service("/ui", dashboard)
}

/// Headers for the dashboard's files. What the page may load is in a policy
/// that its build writes into `index.html` (`ui/svelte.config.js`); a page
/// cannot forbid its own framing there.
async fn protect_dashboard(mut response: axum::response::Response) -> axum::response::Response {
    use axum::http::{HeaderValue, header};
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// Lets pages of the origins [`auth_layer`](auth::auth_layer) accepts read
/// responses. Other pages get no CORS headers, so their preflights fail too.
fn cors_layer(auth_policy: Arc<auth::AuthPolicy>) -> tower_http::cors::CorsLayer {
    use axum::http::Method;
    use tower_http::cors::{AllowHeaders, AllowOrigin, Any, CorsLayer};
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin, request| {
            let host = origin::request_host(&request.headers, &request.uri);
            origin
                .to_str()
                .is_ok_and(|origin| auth_policy.origins.allows_origin(origin, host))
        }))
        .allow_methods([Method::GET, Method::POST, Method::DELETE])
        // `*` would not cover `Authorization`.
        .allow_headers(AllowHeaders::mirror_request())
        .expose_headers(Any)
}

/// One API route. The tier is part of the registration, so a route cannot be
/// added without deciding who may call it.
struct ApiRoute {
    method: axum::http::Method,
    path: &'static str,
    tier: auth::Tier,
    handler: axum::routing::MethodRouter<AppState>,
}

/// Every route of the HTTP API with its authorization tier.
fn api_routes() -> Vec<ApiRoute> {
    use auth::Tier::{Inference, Loopback, Management, Public};
    use axum::http::Method;
    let route = |method, path, tier, handler| ApiRoute {
        method,
        path,
        tier,
        handler,
    };
    let read = |path, tier, handler| route(Method::GET, path, tier, handler);
    let send = |path, tier, handler| route(Method::POST, path, tier, handler);
    vec![
        read("/health", Public, get(health::health)),
        read("/metrics", Public, get(metrics::metrics_handler)),
        // OpenAI-compatible
        send(
            "/v1/chat/completions",
            Inference,
            post(openai::chat_completions),
        ),
        send("/v1/responses", Inference, post(responses::responses)),
        send("/v1/completions", Inference, post(openai::completions)),
        send("/v1/embeddings", Inference, post(openai::embeddings)),
        send("/v1/rerank", Inference, post(rerank::rerank)),
        read("/v1/models", Inference, get(openai::models)),
        read("/v1/models/{id}", Inference, get(openai::model_get)),
        // Ollama-compatible
        send("/api/chat", Inference, post(ollama::chat)),
        send("/api/generate", Inference, post(ollama::generate)),
        read("/api/tags", Inference, get(ollama::tags)),
        // LMForge native: state
        read("/lf/metrics", Inference, get(metrics_api::metrics_digest)),
        read("/lf/status", Inference, get(native::status)),
        read("/lf/status/stream", Inference, get(native::status_stream)),
        read("/lf/hardware", Inference, get(native::hardware)),
        read("/lf/engines", Inference, get(native::engines)),
        read("/lf/sysinfo", Inference, get(sysinfo::sysinfo)),
        read("/lf/model/list", Inference, get(native::model_list)),
        read("/lf/catalog", Inference, get(catalog::catalog_list)),
        read("/lf/config", Inference, get(native::config_get)),
        // LMForge native: logs quote prompts and paths
        read("/lf/logs/list", Management, get(logs_api::logs_list)),
        read("/lf/logs/tail", Management, get(logs_api::logs_tail)),
        read("/lf/logs/stream", Management, get(logs_api::logs_stream)),
        // LMForge native: changes
        send("/lf/config", Management, post(native::config_update)),
        send("/lf/model/switch", Management, post(native::model_switch)),
        send("/lf/model/pull", Management, post(native::model_pull)),
        send("/lf/model/unload", Management, post(native::model_unload)),
        route(
            Method::DELETE,
            "/lf/model/delete/{name}",
            Management,
            delete(native::model_delete),
        ),
        send(
            "/lf/errors/dismiss",
            Management,
            post(native::dismiss_error),
        ),
        send("/lf/storage/apply", Management, post(native::storage_apply)),
        send(
            "/lf/migration/cancel",
            Management,
            post(native::migration_cancel),
        ),
        send(
            "/lf/migration/retry",
            Management,
            post(native::migration_retry),
        ),
        send("/lf/shutdown", Loopback, post(native::shutdown)),
    ]
}

/// Locate the SvelteKit static build for the dashboard.
///
/// Resolution order:
///   1. `LMFORGE_UI_DIR` env var (used by the Docker image to point at
///      `/usr/local/share/lmforge/ui` after the multi-stage `npm run build:web`).
///   2. `$CARGO_MANIFEST_DIR/ui/build-web` for `cargo run` from the repo root.
///
/// Returns `None` when neither path resolves to a directory containing
/// `index.html` — the `/ui` route is then skipped entirely so the daemon
/// keeps booting in environments without a UI bundle.
pub fn resolve_ui_dir() -> Option<std::path::PathBuf> {
    if let Ok(s) = std::env::var("LMFORGE_UI_DIR") {
        let p = std::path::PathBuf::from(s);
        if p.join("index.html").is_file() {
            return Some(p);
        }
    }
    let dev = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("ui")
        .join("build-web");
    if dev.join("index.html").is_file() {
        return Some(dev);
    }
    None
}

/// Whether the bundle in `dir` loads its files from `/ui`. The desktop app's
/// bundle (`npm run build`) loads them from the root, where the daemon has none.
fn is_built_for_ui(dir: &std::path::Path) -> bool {
    std::fs::read_to_string(dir.join("index.html")).is_ok_and(|html| html.contains("\"/ui/_app/"))
}

/// Resolve the effective request body cap in bytes from config + env.
/// `LMFORGE_MAX_BODY_MB`, when set, wins over the config value so ops can
/// bump the limit without editing config.toml. Bounded to a sane minimum
/// (1 MB) to prevent footgun configs from rejecting normal chat traffic.
pub fn resolve_max_body_bytes(config_mb: usize) -> usize {
    let env_mb = std::env::var("LMFORGE_MAX_BODY_MB")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0);
    let mb = env_mb.unwrap_or(config_mb).max(1);
    mb * 1024 * 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Use a guard to serialise env-var mutation across tests; cargo runs
    /// tests in parallel and `set_var` is process-global.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_bundle_built_for_the_root_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let index = |base: &str| {
            let html =
                format!(r#"<script>import("{base}/_app/immutable/entry/start.js")</script>"#);
            std::fs::write(dir.path().join("index.html"), html).unwrap();
        };
        index("");
        assert!(!is_built_for_ui(dir.path()));
        index("/ui");
        assert!(is_built_for_ui(dir.path()));
    }

    #[tokio::test]
    async fn dashboard_responses_forbid_framing() {
        use axum::http::header;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<html></html>").unwrap();
        let router =
            serve_dashboard(Router::new(), dir.path()).route("/health", get(|| async { "ok" }));
        let headers = async |path: &str| {
            let request = axum::http::Request::get(path)
                .body(axum::body::Body::empty())
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK, "{path}");
            response.headers().clone()
        };
        for path in ["/ui", "/ui/", "/ui/index.html", "/ui/models"] {
            let headers = headers(path).await;
            assert_eq!(
                headers[header::CONTENT_SECURITY_POLICY],
                "frame-ancestors 'none'",
                "{path}"
            );
            assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
        }
        let api = headers("/health").await;
        assert!(!api.contains_key(header::CONTENT_SECURITY_POLICY));
    }

    /// The tiers are an HTTP contract (docs/contracts/http-auth.md): a change
    /// here is a change there.
    #[test]
    fn every_registered_route_has_the_documented_tier() {
        let mut actual: Vec<String> = api_routes()
            .iter()
            .filter(|r| !r.path.starts_with("/v1/") && !r.path.starts_with("/api/"))
            .map(|r| format!("{:?} {} {}", r.tier, r.method, r.path))
            .collect();
        actual.sort();
        assert_eq!(
            actual,
            [
                "Inference GET /lf/catalog",
                "Inference GET /lf/config",
                "Inference GET /lf/engines",
                "Inference GET /lf/hardware",
                "Inference GET /lf/metrics",
                "Inference GET /lf/model/list",
                "Inference GET /lf/status",
                "Inference GET /lf/status/stream",
                "Inference GET /lf/sysinfo",
                "Loopback POST /lf/shutdown",
                "Management DELETE /lf/model/delete/{name}",
                "Management GET /lf/logs/list",
                "Management GET /lf/logs/stream",
                "Management GET /lf/logs/tail",
                "Management POST /lf/config",
                "Management POST /lf/errors/dismiss",
                "Management POST /lf/migration/cancel",
                "Management POST /lf/migration/retry",
                "Management POST /lf/model/pull",
                "Management POST /lf/model/switch",
                "Management POST /lf/model/unload",
                "Management POST /lf/storage/apply",
                "Public GET /health",
                "Public GET /metrics",
            ]
        );
        for r in api_routes() {
            if r.path.starts_with("/v1/") || r.path.starts_with("/api/") {
                assert_eq!(r.tier, auth::Tier::Inference, "{}", r.path);
            }
        }
    }

    #[test]
    fn keep_alive_accepts_durations_and_whole_seconds() {
        for (value, expected) in [
            (serde_json::json!("5m"), Some("5m")),
            (serde_json::json!(300), Some("300")),
            (serde_json::json!(null), None),
        ] {
            let request = serde_json::json!({ "keep_alive": value });
            assert_eq!(requested_keep_alive(&request).unwrap().as_deref(), expected);
        }
        let absent = serde_json::json!({});
        assert_eq!(requested_keep_alive(&absent).unwrap(), None);
    }

    #[test]
    fn fractional_keep_alive_is_rejected_with_400_instead_of_panicking() {
        for value in [5.5, 1e300] {
            let request = serde_json::json!({ "keep_alive": value });
            let resp = requested_keep_alive(&request).unwrap_err();
            assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn load_error_body_stays_valid_json_when_the_message_quotes_stderr() {
        let message = r#"Failed to load model: exited: error "bad" path C:\models\x"#;
        let resp = load_error_response(axum::http::StatusCode::SERVICE_UNAVAILABLE, message);
        assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            resp.headers()[axum::http::header::CONTENT_TYPE],
            "application/json"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["message"], message);
    }

    #[test]
    fn body_limit_uses_config_when_env_unset() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: serialised via ENV_LOCK; no concurrent reads of this var
        // happen elsewhere in the test binary.
        unsafe {
            std::env::remove_var("LMFORGE_MAX_BODY_MB");
        }
        assert_eq!(resolve_max_body_bytes(32), 32 * 1024 * 1024);
        assert_eq!(resolve_max_body_bytes(64), 64 * 1024 * 1024);
    }

    #[test]
    fn body_limit_env_overrides_config() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: serialised via ENV_LOCK.
        unsafe {
            std::env::set_var("LMFORGE_MAX_BODY_MB", "128");
        }
        assert_eq!(resolve_max_body_bytes(32), 128 * 1024 * 1024);
        // SAFETY: serialised via ENV_LOCK.
        unsafe {
            std::env::remove_var("LMFORGE_MAX_BODY_MB");
        }
    }

    #[test]
    fn body_limit_floors_to_one_mb() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: serialised via ENV_LOCK.
        unsafe {
            std::env::remove_var("LMFORGE_MAX_BODY_MB");
        }
        assert_eq!(resolve_max_body_bytes(0), 1024 * 1024);
    }

    #[test]
    fn body_limit_ignores_malformed_env() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: serialised via ENV_LOCK.
        unsafe {
            std::env::set_var("LMFORGE_MAX_BODY_MB", "not-a-number");
        }
        assert_eq!(resolve_max_body_bytes(16), 16 * 1024 * 1024);
        // SAFETY: serialised via ENV_LOCK.
        unsafe {
            std::env::remove_var("LMFORGE_MAX_BODY_MB");
        }
    }

    // ── pull_in_flight guard behaviour ─────────────────────────────────────────

    #[test]
    fn pull_in_flight_starts_false() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn pull_in_flight_cas_blocks_second_pull() {
        use std::sync::atomic::Ordering;
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        // First caller: compare-and-swap false -> true succeeds.
        let first = flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst);
        assert!(first.is_ok(), "first acquire must succeed");

        // Second caller while first holds the flag: must fail (already true).
        let second = flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst);
        assert!(
            second.is_err(),
            "second acquire must fail while flag is held"
        );

        // Release.
        flag.store(false, Ordering::SeqCst);

        // Third caller after release: must succeed again.
        let third = flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst);
        assert!(third.is_ok(), "third acquire must succeed after release");
    }

    #[test]
    fn pull_in_flight_is_arc_shareable() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag2 = flag.clone();
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(flag2.load(std::sync::atomic::Ordering::SeqCst));
    }
}
