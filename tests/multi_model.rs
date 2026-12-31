//! Multi-model integration tests — Layer 1 (mocked, no GPU required)
//!
//! These tests exercise the orchestrator and HTTP handler layer without
//! spawning real engine sub-processes. A `FakeEngineManager` task handles
//! `ManagerCommand::EnsureModel` by returning pre-configured ports, while
//! `wiremock` stands up real HTTP servers on those ports to receive proxied
//! requests.
//!
//! Run with:
//!   cargo test multi_model -- --nocapture
//!
//! Default models (used only in doc comments / error messages; no real pull needed):
//!   EMBED_MODEL = qwen3-embed:0.6b:4bit   (overridable via env var)
//!   CHAT_MODEL  = qwen3.5:4b:4bit         (overridable via env var)

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::future::join_all;
use serde_json::{Value, json};
use tokio::sync::{RwLock, broadcast, mpsc};
use tower::ServiceExt; // for `oneshot`
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use lmforge::engine::manager::{EngineMetrics, EngineState, EngineStatus, ManagerCommand};
use lmforge::engine::registry::EngineConfig;
use lmforge::model::index::{ModelCapabilities, ModelEntry, ModelIndex};
use lmforge::server::AppState;

// ─────────────────────────────────────────────────────────────────────────────
// Model ID constants — change here to test with different models.
// These can also be overridden via env vars LMFORGE_EMBED_MODEL / LMFORGE_CHAT_MODEL.
// ─────────────────────────────────────────────────────────────────────────────
const DEFAULT_EMBED_MODEL: &str = "qwen3-embed:0.6b:4bit";
const DEFAULT_CHAT_MODEL: &str = "qwen3.5:4b:4bit";

fn embed_model() -> String {
    std::env::var("LMFORGE_EMBED_MODEL").unwrap_or_else(|_| DEFAULT_EMBED_MODEL.to_string())
}

fn chat_model() -> String {
    std::env::var("LMFORGE_CHAT_MODEL").unwrap_or_else(|_| DEFAULT_CHAT_MODEL.to_string())
}

// ─────────────────────────────────────────────────────────────────────────────
// Test Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// A fake engine config — enough to satisfy AppState construction.
fn fake_engine_config() -> EngineConfig {
    EngineConfig {
        id: "omlx".to_string(),
        name: "oMLX (test stub)".to_string(),
        version: "0.3.0".to_string(),
        matches_fallback: true,
        install_method: "brew".to_string(),
        model_format: "mlx".to_string(),
        hf_org: "mlx-community".to_string(),
        start_cmd: "omlx".to_string(),
        health_endpoint: "/health".to_string(),
        supports_embeddings: true,
        ..Default::default()
    }
}

/// Minimal `models.json` written to a temp dir.  
/// Returns the temp dir (must stay alive for the test duration).
fn write_model_index(
    dir: &std::path::Path,
    entries: &[(
        &str, // model id
        &str, // path suffix
        bool, // chat
        bool, // embeddings
    )],
) {
    let models: Vec<ModelEntry> = entries
        .iter()
        .map(|(id, suffix, chat, embeddings)| ModelEntry {
            id: id.to_string(),
            path: dir
                .join("models")
                .join(suffix)
                .to_string_lossy()
                .to_string(),
            format: "mlx".to_string(),
            engine: "omlx".to_string(),
            hf_repo: None,
            size_bytes: 0,
            capabilities: ModelCapabilities {
                chat: *chat,
                embeddings: *embeddings,
                embedding_dims: if *embeddings { Some(1536) } else { None },
                ..Default::default()
            },
            added_at: "2025-01-01".to_string(),
        })
        .collect();

    let index = ModelIndex {
        schema_version: 1,
        models,
        ..Default::default()
    };
    std::fs::write(
        dir.join("models.json"),
        serde_json::to_string_pretty(&index).unwrap(),
    )
    .unwrap();
}

/// A `FakeEngineManager` that runs in a background Tokio task.
///
/// Instead of loading real models, it resolves `EnsureModel` commands by
/// looking up the model ID in a pre-configured `port_map`. This lets tests
/// route requests to wiremock servers without any subprocess spawning.
fn spawn_fake_manager(port_map: HashMap<String, u16>, mut cmd_rx: mpsc::Receiver<ManagerCommand>) {
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                ManagerCommand::EnsureModel {
                    model_id,
                    keep_alive_override: _,
                    for_request: _,
                    reply,
                } => {
                    let result = port_map
                        .get(&model_id)
                        .copied()
                        .map(|port| lmforge::engine::manager::ModelHandle {
                            port,
                            inflight: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
                        })
                        .ok_or_else(|| {
                            anyhow::anyhow!("FakeEngineManager: unknown model '{}'", model_id)
                        });
                    let _ = reply.send(result);
                }
                ManagerCommand::UnloadModel(_, done) | ManagerCommand::UnloadAll(done) => {
                    let _ = done.send(());
                }
            }
        }
    });
}

/// Build a minimal `AppState` wired to a `FakeEngineManager`.
fn build_app_state(
    data_dir: PathBuf,
    port_map: HashMap<String, u16>,
    embed_batch_size: usize,
) -> (axum::Router, broadcast::Sender<EngineState>) {
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (status_tx, _) = broadcast::channel(16);
    let engine_config = fake_engine_config();

    let engine_state = Arc::new(RwLock::new(EngineState {
        overall_status: EngineStatus::Ready,
        engine_id: engine_config.id.clone(),
        engine_version: engine_config.version.clone(),
        running_models: HashMap::new(),
        metrics: EngineMetrics::default(),
        last_errors: HashMap::new(),
        dismissed_errors: HashMap::new(),
    }));

    let mut cfg = lmforge::config::LmForgeConfig::default();
    cfg.orchestrator.embed_batch_size = embed_batch_size;

    let state = AppState {
        engine_state,
        engine_config,
        residency_kind: lmforge::engine::ResidencyKind::ProcessPool,
        adapter: Arc::new(lmforge::engine::adapter::EngineAdapterInstance::Omlx(
            lmforge::engine::adapters::omlx::OmlxAdapter::default(),
        )),
        models_dir: data_dir.join("models"),
        data_dir,
        memory_limits: Default::default(),
        api_key_set: false,
        admin_key_set: false,
        bind_address: "127.0.0.1:11430".to_string(),
        config: Arc::new(RwLock::new(cfg)),
        command_tx: cmd_tx,
        status_tx: status_tx.clone(),
        pull_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        active_pull: Arc::new(RwLock::new(None)),
        migration_status: Arc::new(RwLock::new(None)),
        migration_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    spawn_fake_manager(port_map, cmd_rx);

    // Tests run via tower::Service::oneshot which doesn't go through TcpListener
    // so ConnectInfo is absent; using unsafe_disable_auth keeps the test
    // surface focused on routing/handler behaviour rather than auth wiring.
    let auth_policy = Arc::new(lmforge::server::auth::AuthPolicy::from_config(
        lmforge::server::auth::Keys::default(),
        &toml::from_str("unsafe_disable_auth = true").unwrap(),
    ));
    let concurrency = lmforge::server::concurrency::ConcurrencyLimit::new(0, 0);
    let router = lmforge::server::build_router(state, auth_policy, concurrency, 32 * 1024 * 1024);
    (router, status_tx)
}

/// Fire a `POST` request through the axum router as a `tower::Service`.
async fn post(router: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-01 — Embed model rejected at /v1/chat/completions
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc01_embed_model_rejected_at_chat_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let embed = embed_model();

    write_model_index(tmp.path(), &[(embed.as_str(), "embed", false, true)]);

    let (router, _) = build_app_state(tmp.path().to_owned(), HashMap::new(), 128);

    let (status, body) = post(
        &router,
        "/v1/chat/completions",
        json!({
            "model": embed,
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false
        }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "Expected 400, got: {body}");
    let msg = body["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("embedding") || msg.contains("embed"),
        "Error message should mention 'embedding', got: {msg}"
    );
    println!("✓ TC-01 passed — embed model correctly rejected at chat endpoint");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-02 — Chat model rejected at /v1/embeddings
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc02_chat_model_rejected_at_embeddings_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let chat = chat_model();

    write_model_index(tmp.path(), &[(chat.as_str(), "chat", true, false)]);

    let (router, _) = build_app_state(tmp.path().to_owned(), HashMap::new(), 128);

    let (status, body) = post(
        &router,
        "/v1/embeddings",
        json!({"model": chat, "input": "hello world"}),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "Expected 400, got: {body}");
    let msg = body["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("embedding") || msg.contains("embed"),
        "Error message should mention embedding capability, got: {msg}"
    );
    println!("✓ TC-02 passed — chat model correctly rejected at embeddings endpoint");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-03 — Correct port dispatch: embed → port-A, chat → port-B
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc03_correct_port_dispatch_two_models() {
    let tmp = tempfile::tempdir().unwrap();
    let embed = embed_model();
    let chat = chat_model();

    write_model_index(
        tmp.path(),
        &[
            (embed.as_str(), "embed", false, true),
            (chat.as_str(), "chat", true, false),
        ],
    );

    // Start two mock engine servers
    let embed_server = MockServer::start().await;
    let chat_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [{"object": "embedding", "embedding": vec![0.1f32; 16], "index": 0}],
            "model": embed,
            "usage": {"prompt_tokens": 5, "total_tokens": 5}
        })))
        .mount(&embed_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "choices": [{"message": {"role": "assistant", "content": "hello"}, "index": 0, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6}
        })))
        .mount(&chat_server)
        .await;

    let port_map = HashMap::from([
        (embed.clone(), embed_server.address().port()),
        (chat.clone(), chat_server.address().port()),
    ]);

    let (router, _) = build_app_state(tmp.path().to_owned(), port_map, 128);

    let (s1, b1) = post(
        &router,
        "/v1/embeddings",
        json!({"model": embed, "input": "test embedding"}),
    )
    .await;

    let (s2, b2) = post(
        &router,
        "/v1/chat/completions",
        json!({"model": chat, "messages": [{"role": "user", "content": "hi"}], "stream": false}),
    )
    .await;

    assert_eq!(s1, StatusCode::OK, "Embed failed: {b1}");
    assert_eq!(s2, StatusCode::OK, "Chat failed: {b2}");

    // Validate each landed on its own server
    assert_eq!(
        embed_server.received_requests().await.unwrap().len(),
        1,
        "Embed server should have 1 request"
    );
    assert_eq!(
        chat_server.received_requests().await.unwrap().len(),
        1,
        "Chat server should have 1 request"
    );

    println!("✓ TC-03 passed — embed and chat requests correctly dispatched to separate ports");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-04 — Concurrent 10-embed burst
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc04_concurrent_10_embed_requests() {
    const N: usize = 10;
    let tmp = tempfile::tempdir().unwrap();
    let embed = embed_model();

    write_model_index(tmp.path(), &[(embed.as_str(), "embed", false, true)]);

    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [{"object": "embedding", "embedding": vec![0.0f32; 1536], "index": 0}],
            "model": embed,
            "usage": {"prompt_tokens": 3, "total_tokens": 3}
        })))
        .expect(N as u64)
        .mount(&mock_server)
        .await;

    let port_map = HashMap::from([(embed.clone(), mock_server.address().port())]);
    let (router, _) = build_app_state(tmp.path().to_owned(), port_map, 128);

    let start = Instant::now();
    let tasks: Vec<_> = (0..N)
        .map(|i| {
            let r = router.clone();
            let m = embed.clone();
            tokio::spawn(async move {
                post(
                    &r,
                    "/v1/embeddings",
                    json!({"model": m, "input": format!("concurrent test sentence {i}")}),
                )
                .await
            })
        })
        .collect();

    let results = join_all(tasks).await;
    let elapsed = start.elapsed();

    let mut ok_count = 0;
    for (i, r) in results.iter().enumerate() {
        let (status, body) = r.as_ref().unwrap();
        assert_eq!(*status, StatusCode::OK, "Request {i} failed: {body}");
        assert!(
            body["data"].is_array(),
            "Request {i} response missing 'data': {body}"
        );
        ok_count += 1;
    }

    mock_server.verify().await;
    println!("✓ TC-04 passed — {ok_count}/{N} concurrent embed requests succeeded in {elapsed:?}");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-05 — Sequential 10-chat completions
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc05_sequential_10_chat_completions() {
    const N: usize = 10;
    let tmp = tempfile::tempdir().unwrap();
    let chat = chat_model();

    write_model_index(tmp.path(), &[(chat.as_str(), "chat", true, false)]);

    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-seq",
            "object": "chat.completion",
            "choices": [{"message": {"role": "assistant", "content": "pong"}, "index": 0, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 1, "total_tokens": 5}
        })))
        .expect(N as u64)
        .mount(&mock_server)
        .await;

    let port_map = HashMap::from([(chat.clone(), mock_server.address().port())]);
    let (router, _) = build_app_state(tmp.path().to_owned(), port_map, 128);

    let mut latencies = Vec::with_capacity(N);
    for i in 0..N {
        let t = Instant::now();
        let (status, body) = post(
            &router,
            "/v1/chat/completions",
            json!({
                "model": chat,
                "messages": [{"role": "user", "content": format!("ping {i}")}],
                "stream": false
            }),
        )
        .await;
        latencies.push(t.elapsed());
        assert_eq!(status, StatusCode::OK, "Request {i} failed: {body}");
        let content = body["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("");
        assert!(!content.is_empty(), "Request {i} returned empty content");
    }

    mock_server.verify().await;

    let avg_ms = latencies.iter().map(|d| d.as_millis()).sum::<u128>() / N as u128;
    println!("✓ TC-05 passed — {N} sequential chat completions, avg latency: {avg_ms}ms");
    for (i, l) in latencies.iter().enumerate() {
        println!("   req[{i:02}] = {}ms", l.as_millis());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-06 — Interleaved embed + chat, 10 of each (20 total, sequential)
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc06_interleaved_embed_and_chat_requests() {
    const N: usize = 10;
    let tmp = tempfile::tempdir().unwrap();
    let embed = embed_model();
    let chat = chat_model();

    write_model_index(
        tmp.path(),
        &[
            (embed.as_str(), "embed", false, true),
            (chat.as_str(), "chat", true, false),
        ],
    );

    let embed_server = MockServer::start().await;
    let chat_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [{"object": "embedding", "embedding": vec![0.5f32; 1536], "index": 0}],
            "model": embed,
            "usage": {"prompt_tokens": 3, "total_tokens": 3}
        })))
        .expect(N as u64)
        .mount(&embed_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-interleaved",
            "object": "chat.completion",
            "choices": [{"message": {"role": "assistant", "content": "ack"}, "index": 0, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 1, "total_tokens": 5}
        })))
        .expect(N as u64)
        .mount(&chat_server)
        .await;

    let port_map = HashMap::from([
        (embed.clone(), embed_server.address().port()),
        (chat.clone(), chat_server.address().port()),
    ]);
    let (router, _) = build_app_state(tmp.path().to_owned(), port_map, 128);

    // Alternate: embed, chat, embed, chat... × N
    for i in 0..N {
        let (s1, b1) = post(
            &router,
            "/v1/embeddings",
            json!({"model": embed, "input": format!("interleaved embed {i}")}),
        )
        .await;
        assert_eq!(s1, StatusCode::OK, "Embed req {i} failed: {b1}");

        let (s2, b2) = post(
            &router,
            "/v1/chat/completions",
            json!({"model": chat, "messages": [{"role": "user", "content": format!("turn {i}")}], "stream": false}),
        )
        .await;
        assert_eq!(s2, StatusCode::OK, "Chat req {i} failed: {b2}");
    }

    embed_server.verify().await;
    chat_server.verify().await;

    println!(
        "✓ TC-06 passed — {N} interleaved embed+chat pairs, all routed correctly (embed→port:{}, chat→port:{})",
        embed_server.address().port(),
        chat_server.address().port()
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-07 — Role mismatch: same model loaded as Embed, chat request should fail
//
// Note: because we are using a FakeEngineManager (not the real EngineManager),
// the role-mismatch guard inside `handle_ensure_model` is not executed here.
// What we DO validate is the *capability gate* in the HTTP handler — the
// models.json says chat=false for the embed model, so the handler rejects the
// request with 400 before it ever reaches the manager.
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc07_role_mismatch_embed_model_cannot_chat() {
    let tmp = tempfile::tempdir().unwrap();
    let embed = embed_model();

    // The model is registered as embed-only
    write_model_index(tmp.path(), &[(embed.as_str(), "embed", false, true)]);

    let (router, _) = build_app_state(tmp.path().to_owned(), HashMap::new(), 128);

    let (status, body) = post(
        &router,
        "/v1/chat/completions",
        json!({
            "model": embed,
            "messages": [{"role": "user", "content": "are you a chat model?"}],
            "stream": false
        }),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "Should be rejected before reaching manager. Got: {body}"
    );
    println!("✓ TC-07 passed — role mismatch rejected at capability gate (HTTP 400)");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-08 — Batch embedding chunking: 30 inputs split across 3 engine calls
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc08_batch_embedding_chunking() {
    const TOTAL_INPUTS: usize = 30;
    const BATCH_SIZE: usize = 10;
    const EXPECTED_CALLS: u64 = (TOTAL_INPUTS / BATCH_SIZE) as u64; // 3

    let tmp = tempfile::tempdir().unwrap();
    let embed = embed_model();

    write_model_index(tmp.path(), &[(embed.as_str(), "embed", false, true)]);

    let mock_server = MockServer::start().await;

    // The mock returns a single-item data[] per call; the orchestrator merges them.
    // We use a batch_size=10 mock that returns 10 items each time.
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": (0..BATCH_SIZE).map(|i| json!({
                "object": "embedding",
                "embedding": vec![0.1f32; 16],
                "index": i
            })).collect::<Vec<_>>(),
            "model": embed,
            "usage": {"prompt_tokens": 10, "total_tokens": 10}
        })))
        .expect(EXPECTED_CALLS)
        .mount(&mock_server)
        .await;

    let port_map = HashMap::from([(embed.clone(), mock_server.address().port())]);
    let (router, _) = build_app_state(tmp.path().to_owned(), port_map, BATCH_SIZE);

    let inputs: Vec<Value> = (0..TOTAL_INPUTS)
        .map(|i| json!(format!("sentence number {i}")))
        .collect();

    let (status, body) = post(
        &router,
        "/v1/embeddings",
        json!({"model": embed, "input": inputs}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "Batch embed failed: {body}");

    let data = body["data"]
        .as_array()
        .expect("Response should have 'data' array");
    assert_eq!(
        data.len(),
        TOTAL_INPUTS,
        "Merged response should have {TOTAL_INPUTS} items, got {}",
        data.len()
    );

    // Verify index fields are re-numbered sequentially 0..29
    for (i, item) in data.iter().enumerate() {
        let idx = item["index"]
            .as_u64()
            .expect("each item should have an 'index'");
        assert_eq!(idx, i as u64, "Item {i} has wrong index: {idx}");
    }

    mock_server.verify().await;
    println!(
        "✓ TC-08 passed — {TOTAL_INPUTS} inputs split into {EXPECTED_CALLS} engine calls of {BATCH_SIZE}, \
         merged with correct sequential indices"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-09 — Request body limit enforced (axum 413) and configurable
// ─────────────────────────────────────────────────────────────────────────────
//
// Regression for the VLM body-size ceiling that was tripping DocIntel: axum's
// default 2 MB cap rejected high-DPI PDF page renders sent as base64 image
// data URLs. We now expose `max_request_body_mb` (default 32 MB, env override
// `LMFORGE_MAX_BODY_MB`). This test pins both ends of the contract:
//   1. A body just over the configured limit returns 413 Payload Too Large.
//   2. A body just under the limit gets through to the handler.
#[tokio::test]
async fn tc09_request_body_limit_enforced_and_configurable() {
    use axum::body::to_bytes;
    use lmforge::server::auth::AuthPolicy;
    use lmforge::server::concurrency::ConcurrencyLimit;

    let tmp = tempfile::tempdir().unwrap();
    let chat = chat_model();
    write_model_index(tmp.path(), &[(chat.as_str(), "chat", false, false)]);

    // Build router with a deliberately tiny 1 MB cap so we don't have to
    // round-trip megabytes of payload to test the boundary.
    let limit_bytes = 1024 * 1024;
    let port_map: HashMap<String, u16> = HashMap::new();
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (status_tx, _) = broadcast::channel(16);
    let engine_config = fake_engine_config();
    let engine_state = Arc::new(RwLock::new(EngineState {
        overall_status: EngineStatus::Ready,
        engine_id: engine_config.id.clone(),
        engine_version: engine_config.version.clone(),
        running_models: HashMap::new(),
        metrics: EngineMetrics::default(),
        last_errors: HashMap::new(),
        dismissed_errors: HashMap::new(),
    }));
    let cfg = lmforge::config::LmForgeConfig::default();
    let state = AppState {
        engine_state,
        engine_config,
        residency_kind: lmforge::engine::ResidencyKind::ProcessPool,
        adapter: Arc::new(lmforge::engine::adapter::EngineAdapterInstance::Omlx(
            lmforge::engine::adapters::omlx::OmlxAdapter::default(),
        )),
        models_dir: tmp.path().join("models"),
        data_dir: tmp.path().to_path_buf(),
        memory_limits: Default::default(),
        api_key_set: false,
        admin_key_set: false,
        bind_address: "127.0.0.1:11430".to_string(),
        config: Arc::new(RwLock::new(cfg)),
        command_tx: cmd_tx,
        status_tx,
        pull_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        active_pull: Arc::new(RwLock::new(None)),
        migration_status: Arc::new(RwLock::new(None)),
        migration_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    spawn_fake_manager(port_map, cmd_rx);

    let auth_policy = Arc::new(AuthPolicy::from_config(
        lmforge::server::auth::Keys::default(),
        &toml::from_str("unsafe_disable_auth = true").unwrap(),
    ));
    let concurrency = ConcurrencyLimit::new(0, 0);
    let router = lmforge::server::build_router(state, auth_policy, concurrency, limit_bytes);

    // ── Over the limit: handler must never see this; axum returns 413.
    let oversized_payload = vec![b'x'; limit_bytes + 1024];
    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(oversized_payload))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "body just over {limit_bytes}-byte cap should 413"
    );

    // ── Under the limit: must NOT 413. Body is bogus JSON so the handler
    //    will reject it later (400/422), but that proves the framework
    //    accepted the upload — which is the contract being tested here.
    let undersized_payload = vec![b'x'; limit_bytes - 1024];
    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(undersized_payload))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_ne!(
        resp.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "body under cap must not 413; got {}",
        resp.status()
    );
    let _ = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();

    println!("✓ TC-09 passed — body limit enforced at {limit_bytes} bytes");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-10: /lf/metrics returns a valid JSON digest
// ─────────────────────────────────────────────────────────────────────────────
//
// Smoke-tests the new dashboard data feed: /lf/metrics must always emit a
// well-formed JSON object so the SvelteKit dashboard never blanks out, even
// before the recorder has accumulated traffic.
#[tokio::test]
async fn tc10_metrics_digest_returns_valid_json() {
    use axum::body::to_bytes;

    let tmp = tempfile::tempdir().unwrap();
    let chat = chat_model();
    write_model_index(tmp.path(), &[(chat.as_str(), "chat", true, false)]);
    let (router, _) = build_app_state(tmp.path().to_owned(), HashMap::new(), 128);

    let req = Request::builder()
        .method("GET")
        .uri("/lf/metrics")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&body).expect("digest must be valid JSON");

    // Stable contract for the dashboard: these keys must always be present.
    for k in [
        "endpoints",
        "requests_total",
        "errors_total",
        "error_rate",
        "active_models",
        "model_loads",
        "image_inputs",
        "auth_rejections",
        "uptime_secs",
        "recorder_unavailable",
    ] {
        assert!(v.get(k).is_some(), "digest missing key {k}: {v}");
    }
    assert!(v["endpoints"].is_object());
    assert!(v["image_inputs"].is_object());

    println!("✓ TC-10 passed — /lf/metrics digest schema is stable");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-11: /lf/logs/list returns 200 + JSON even when logs dir is empty
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc11_logs_list_handles_empty_dir() {
    use axum::body::to_bytes;

    let tmp = tempfile::tempdir().unwrap();
    let chat = chat_model();
    write_model_index(tmp.path(), &[(chat.as_str(), "chat", true, false)]);
    let (router, _) = build_app_state(tmp.path().to_owned(), HashMap::new(), 128);

    let req = Request::builder()
        .method("GET")
        .uri("/lf/logs/list")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(v["components"].is_array());

    println!("✓ TC-11 passed — /lf/logs/list emits empty index without error");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-12: /lf/logs/tail honours bounds and returns 404 for unknown components
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc12_logs_tail_404s_unknown_component() {
    let tmp = tempfile::tempdir().unwrap();
    let chat = chat_model();
    write_model_index(tmp.path(), &[(chat.as_str(), "chat", true, false)]);
    let (router, _) = build_app_state(tmp.path().to_owned(), HashMap::new(), 128);

    let req = Request::builder()
        .method("GET")
        .uri("/lf/logs/tail?component=does-not-exist&stream=stderr&lines=10")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    println!("✓ TC-12 passed — /lf/logs/tail 404s on missing files");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-13: /lf/logs/tail rejects invalid stream names
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc13_logs_tail_rejects_path_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    let chat = chat_model();
    write_model_index(tmp.path(), &[(chat.as_str(), "chat", true, false)]);
    let (router, _) = build_app_state(tmp.path().to_owned(), HashMap::new(), 128);

    let req = Request::builder()
        .method("GET")
        .uri("/lf/logs/tail?component=anything&stream=../etc/passwd")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    println!("✓ TC-13 passed — invalid stream values rejected");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-14: GET /lf/model/list resolves a v2 (relative) index against a custom
//        models_dir decoupled from data_dir — the virtio-fs sharing scenario.
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc14_model_list_resolves_relative_index_against_custom_models_dir() {
    use axum::body::to_bytes;
    use lmforge::server::auth::AuthPolicy;
    use lmforge::server::concurrency::ConcurrencyLimit;

    // data_dir and models_dir are intentionally different directories.
    let data_tmp = tempfile::tempdir().unwrap();
    let models_tmp = tempfile::tempdir().unwrap();
    let data_dir = data_tmp.path().to_path_buf();
    let models_dir = models_tmp.path().to_path_buf();

    // A model living under the (custom) models_dir.
    let model_subdir = models_dir.join("qwen3-test");
    std::fs::create_dir_all(&model_subdir).unwrap();

    // Persist via the index API so the on-disk form is the v2 relative shape.
    let idx = ModelIndex {
        schema_version: 2,
        models: vec![ModelEntry {
            id: "qwen3:test".to_string(),
            path: model_subdir.to_string_lossy().to_string(),
            format: "mlx".to_string(),
            engine: "mlx".to_string(),
            hf_repo: None,
            size_bytes: 0,
            capabilities: ModelCapabilities {
                chat: true,
                ..Default::default()
            },
            added_at: "2025-01-01".to_string(),
        }],
        ..Default::default()
    };
    idx.save(&data_dir, &models_dir).unwrap();

    // On disk the path must be relative (portable).
    let raw = std::fs::read_to_string(data_dir.join("models.json")).unwrap();
    assert!(
        raw.contains("\"qwen3-test\""),
        "expected relative path on disk: {raw}"
    );

    // Build AppState with the decoupled dirs.
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (status_tx, _) = broadcast::channel(16);
    let engine_config = fake_engine_config();
    let engine_state = Arc::new(RwLock::new(EngineState {
        overall_status: EngineStatus::Ready,
        engine_id: engine_config.id.clone(),
        engine_version: engine_config.version.clone(),
        running_models: HashMap::new(),
        metrics: EngineMetrics::default(),
        last_errors: HashMap::new(),
        dismissed_errors: HashMap::new(),
    }));
    let state = AppState {
        engine_state,
        engine_config,
        residency_kind: lmforge::engine::ResidencyKind::ProcessPool,
        adapter: Arc::new(lmforge::engine::adapter::EngineAdapterInstance::Omlx(
            lmforge::engine::adapters::omlx::OmlxAdapter::default(),
        )),
        models_dir: models_dir.clone(),
        data_dir: data_dir.clone(),
        memory_limits: Default::default(),
        api_key_set: false,
        admin_key_set: false,
        bind_address: "127.0.0.1:11430".to_string(),
        config: Arc::new(RwLock::new(lmforge::config::LmForgeConfig::default())),
        command_tx: cmd_tx,
        status_tx,
        pull_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        active_pull: Arc::new(RwLock::new(None)),
        migration_status: Arc::new(RwLock::new(None)),
        migration_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    spawn_fake_manager(HashMap::new(), cmd_rx);

    let auth_policy = Arc::new(AuthPolicy::from_config(
        lmforge::server::auth::Keys::default(),
        &toml::from_str("unsafe_disable_auth = true").unwrap(),
    ));
    let concurrency = ConcurrencyLimit::new(0, 0);
    let router = lmforge::server::build_router(state, auth_policy, concurrency, 1024 * 1024);

    let req = Request::builder()
        .method("GET")
        .uri("/lf/model/list")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();

    // The API must return the ABSOLUTE path resolved against the custom models_dir.
    let returned = v["models"][0]["path"].as_str().unwrap();
    assert_eq!(returned, model_subdir.to_string_lossy());
    assert!(
        returned.starts_with(&*models_dir.to_string_lossy()),
        "list path must resolve under custom models_dir: {returned}"
    );

    println!("✓ TC-14 passed — relative index resolves against custom models_dir");
}

// ─────────────────────────────────────────────────────────────────────────────
// TC-15: /lf/status.metrics is populated from real sources after traffic
//        (QUALITY-PLAN-2026-09 §1.2 — was a permanent `EngineMetrics::default()`
//        stub; StatusBar.svelte reads these fields and used to show "—" forever).
// ─────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn tc15_status_metrics_populated_after_traffic() {
    use axum::body::to_bytes;

    // Idempotent — safe even if another test in this binary already called it.
    // DAEMON_START is stamped on the *first* call, so give it a moment to tick
    // past zero whole seconds before asserting uptime_secs > 0 below.
    lmforge::server::metrics::init();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    let tmp = tempfile::tempdir().unwrap();
    let chat = chat_model();
    write_model_index(tmp.path(), &[(chat.as_str(), "chat", true, false)]);

    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-tc15",
            "object": "chat.completion",
            "choices": [{"message": {"role": "assistant", "content": "pong"}, "index": 0, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 1, "total_tokens": 5}
        })))
        .mount(&mock_server)
        .await;

    let port_map = HashMap::from([(chat.clone(), mock_server.address().port())]);
    let (router, _) = build_app_state(tmp.path().to_owned(), port_map, 128);

    // At least one served request so requests_total has something to report.
    let (status, body) = post(
        &router,
        "/v1/chat/completions",
        json!({"model": chat, "messages": [{"role": "user", "content": "ping"}], "stream": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "chat request failed: {body}");

    let req = Request::builder()
        .method("GET")
        .uri("/lf/status")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();

    // Shape must be unchanged (breaking-API guard) — all four fields present.
    let m = &v["metrics"];
    for k in [
        "requests_total",
        "ttft_avg_ms",
        "uptime_secs",
        "restart_count",
    ] {
        assert!(m.get(k).is_some(), "metrics missing field {k}: {m}");
    }

    assert!(
        m["requests_total"].as_u64().unwrap_or(0) >= 1,
        "expected requests_total >= 1 after serving a request, got: {m}"
    );
    assert!(
        m["uptime_secs"].as_u64().unwrap_or(0) >= 1,
        "expected uptime_secs >= 1 after the daemon has been up >1s, got: {m}"
    );

    println!("✓ TC-15 passed — /lf/status.metrics reflects real traffic: {m}");
}
