//! `/api/chat` and `/api/generate` as an Ollama client sees them, through the real
//! router and a wiremock engine.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tokio::sync::{RwLock, broadcast, mpsc};
use tower::ServiceExt;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use lmforge::engine::manager::{EngineMetrics, EngineState, EngineStatus, ManagerCommand};
use lmforge::engine::registry::EngineConfig;
use lmforge::model::index::{ModelCapabilities, ModelEntry, ModelIndex};
use lmforge::server::AppState;

const MODEL: &str = "asked:for";

fn write_model_index(dir: &std::path::Path) {
    let index = ModelIndex {
        schema_version: 1,
        models: vec![ModelEntry {
            id: MODEL.to_string(),
            path: dir
                .join("models")
                .join("folder-name")
                .to_string_lossy()
                .to_string(),
            format: "mlx".to_string(),
            engine: "omlx".to_string(),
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
    std::fs::write(
        dir.join("models.json"),
        serde_json::to_string_pretty(&index).unwrap(),
    )
    .unwrap();
}

fn build_router(data_dir: PathBuf, engine_port: u16) -> axum::Router {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<ManagerCommand>(64);
    let (status_tx, _) = broadcast::channel(16);
    let engine_config = EngineConfig {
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
    };
    let engine_state = Arc::new(RwLock::new(EngineState {
        overall_status: EngineStatus::Ready,
        engine_id: engine_config.id.clone(),
        engine_version: engine_config.version.clone(),
        running_models: HashMap::new(),
        metrics: EngineMetrics::default(),
        last_errors: HashMap::new(),
        dismissed_errors: HashMap::new(),
    }));

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                ManagerCommand::EnsureModel { reply, .. } => {
                    let _ = reply.send(Ok(lmforge::engine::manager::ModelHandle {
                        port: engine_port,
                        inflight: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                    }));
                }
                ManagerCommand::UnloadModel(_, done) | ManagerCommand::UnloadAll(done) => {
                    let _ = done.send(());
                }
            }
        }
    });

    let state = AppState {
        engine_state,
        engine_config,
        adapter: Arc::new(lmforge::engine::adapter::EngineAdapterInstance::Omlx(
            lmforge::engine::adapters::omlx::OmlxAdapter::default(),
        )),
        models_dir: data_dir.join("models"),
        data_dir,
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
    let auth_policy = Arc::new(lmforge::server::auth::AuthPolicy::from_config(
        lmforge::server::auth::Keys::default(),
        &toml::from_str("unsafe_disable_auth = true").unwrap(),
    ));
    let concurrency = lmforge::server::concurrency::ConcurrencyLimit::new(0, 0);
    lmforge::server::build_router(state, auth_policy, concurrency, 32 * 1024 * 1024)
}

const CHAT: &str = "/v1/chat/completions";

/// An engine that answers a chat "Hello!", as a stream only when it is asked for one.
async fn engine() -> MockServer {
    let engine = MockServer::start().await;
    let whole = json!({
        "object": "chat.completion", "model": "folder-name",
        "choices": [{ "message": { "role": "assistant", "content": "Hello!" }, "finish_reason": "length" }],
        "usage": { "prompt_tokens": 9, "completion_tokens": 2 }
    });
    let parts = [
        json!({ "model": "folder-name", "choices": [{ "delta": { "content": "Hel" } }] }),
        json!({ "model": "folder-name", "choices": [{ "delta": { "content": "lo!" }, "finish_reason": "length" }] }),
        json!({ "model": "folder-name", "choices": [], "usage": { "prompt_tokens": 9, "completion_tokens": 2 } }),
    ];
    let stream: String = parts
        .iter()
        .map(|part| format!("data: {part}\n\n"))
        .collect();
    Mock::given(method("POST"))
        .and(path(CHAT))
        .and(body_partial_json(json!({ "stream": true })))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(format!("{stream}data: [DONE]\n\n")),
        )
        .with_priority(1)
        .mount(&engine)
        .await;
    Mock::given(method("POST"))
        .and(path(CHAT))
        .respond_with(ResponseTemplate::new(200).set_body_json(whole))
        .mount(&engine)
        .await;
    let completion = json!({
        "object": "text_completion",
        "choices": [{ "text": " world", "finish_reason": "stop" }]
    });
    Mock::given(method("POST"))
        .and(path("/v1/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion))
        .mount(&engine)
        .await;
    engine
}

/// The lines of the answer.
async fn ask(engine: &MockServer, route: &str, body: Value) -> (StatusCode, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    write_model_index(dir.path());
    let router = build_router(dir.path().to_path_buf(), engine.address().port());
    let request = Request::builder()
        .method("POST")
        .uri(route)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let lines = text.lines().map(|line| serde_json::from_str(line).unwrap());
    (status, lines.collect())
}

/// What the engine was asked, in order.
async fn asked(engine: &MockServer) -> Vec<(String, Value)> {
    let requests = engine.received_requests().await.unwrap();
    let asked = requests.iter().map(|request| {
        let body = serde_json::from_slice(&request.body).unwrap();
        (request.url.path().to_string(), body)
    });
    asked.collect()
}

fn assert_ends_once(lines: &[Value]) {
    let (last, others) = lines.split_last().unwrap();
    assert!(others.iter().all(|line| line["done"] == false), "{lines:?}");
    assert_eq!(last["done"], true);
    assert_eq!(last["done_reason"], "length");
    assert_eq!(last["prompt_eval_count"], 9);
    assert_eq!(last["eval_count"], 2);
    assert!(
        lines.iter().all(|line| line["model"] == "asked:for"),
        "{lines:?}"
    );
}

#[tokio::test]
async fn a_chat_streams_unless_told_not_to_and_ends_once() {
    let engine = engine().await;
    let messages = json!([{ "role": "user", "content": "Hi" }]);
    let chat = json!({ "model": "asked:for", "messages": messages });
    let (status, lines) = ask(&engine, "/api/chat", chat.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let texts: Vec<_> = lines
        .iter()
        .map(|line| &line["message"]["content"])
        .collect();
    assert_eq!(texts, ["Hel", "lo!", ""]);
    assert_ends_once(&lines);

    let mut whole = chat;
    whole["stream"] = false.into();
    let (_, lines) = ask(&engine, "/api/chat", whole).await;
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["message"]["content"], "Hello!");
    assert_ends_once(&lines);
}

#[tokio::test]
async fn generate_is_a_chat_with_one_message_answered_as_response() {
    let engine = engine().await;
    let request = json!({
        "model": "asked:for", "system": "Be brief.", "prompt": "Hi",
        "options": { "num_predict": 20, "stop": ["END"], "seed": 7 }
    });
    let (status, lines) = ask(&engine, "/api/generate", request.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let texts: Vec<_> = lines.iter().map(|line| &line["response"]).collect();
    assert_eq!(texts, ["Hel", "lo!", ""]);
    assert_ends_once(&lines);

    let mut whole = request;
    whole["stream"] = false.into();
    let (_, lines) = ask(&engine, "/api/generate", whole).await;
    assert_eq!(lines[0]["response"], "Hello!");
    assert!(lines[0].get("message").is_none());
    assert_ends_once(&lines);

    for (route, body) in asked(&engine).await {
        assert_eq!(route, CHAT);
        let expected = json!([
            { "role": "system", "content": "Be brief." },
            { "role": "user", "content": "Hi" }
        ]);
        assert_eq!(body["messages"], expected);
        assert_eq!(body["model"], "folder-name");
        assert_eq!(body["max_tokens"], 20);
        assert_eq!(body["stop"], json!(["END"]));
        assert_eq!(body["seed"], 7);
    }
}

#[tokio::test]
async fn an_answer_with_thinking_has_its_token_counts_too() {
    let engine = engine().await;
    let request = json!({ "model": "asked:for", "prompt": "Hi", "think": true, "stream": false });
    let (_, lines) = ask(&engine, "/api/generate", request).await;
    assert_eq!(lines[0]["response"], "Hello!");
    assert_ends_once(&lines);
    let (_, body) = asked(&engine).await.remove(0);
    assert_eq!(body["stream_options"]["include_usage"], true);
}

#[tokio::test]
async fn raw_continues_the_prompt_without_a_template() {
    let engine = engine().await;
    let request = json!({
        "model": "asked:for", "prompt": "Hello", "raw": true, "stream": false,
        "options": { "num_predict": 5 }
    });
    let (_, lines) = ask(&engine, "/api/generate", request).await;
    assert_eq!(lines[0]["response"], " world");
    let (route, body) = asked(&engine).await.remove(0);
    assert_eq!(route, "/v1/completions");
    assert_eq!(body["prompt"], "Hello");
    assert_eq!(body["max_tokens"], 5);
}

#[tokio::test]
async fn a_request_without_input_loads_or_unloads_the_model() {
    let engine = engine().await;
    let nothing = json!({ "model": "asked:for", "messages": [] });
    let goodbye = json!({ "model": "asked:for", "keep_alive": 0 });
    // As Ollama's Python client writes them.
    let python_goodbye = json!({ "model": "asked:for", "keep_alive": 0.0 });
    let python_stay = json!({ "model": "asked:for", "keep_alive": -1.0 });
    for (route, request, reason) in [
        ("/api/generate", &nothing, "load"),
        ("/api/chat", &nothing, "load"),
        ("/api/generate", &goodbye, "unload"),
        ("/api/chat", &goodbye, "unload"),
        ("/api/generate", &python_goodbye, "unload"),
        ("/api/generate", &python_stay, "load"),
    ] {
        let (status, lines) = ask(&engine, route, request.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(lines[0]["done_reason"], reason, "{route}");
    }
    assert!(asked(&engine).await.is_empty());
}

#[tokio::test]
async fn what_cannot_be_done_is_refused_and_an_engine_error_stays_one() {
    let engine = MockServer::start().await;
    let error = json!({ "error": { "message": "too long" } });
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(error))
        .mount(&engine)
        .await;
    for extra in [
        json!({ "suffix": "}" }),
        json!({ "template": "{{ .Prompt }}" }),
    ] {
        let mut request = json!({ "model": "asked:for", "prompt": "Hi" });
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, lines) = ask(&engine, "/api/generate", request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{extra}");
        assert!(lines[0]["error"].is_string(), "{lines:?}");
    }
    assert!(asked(&engine).await.is_empty(), "refused before the engine");
    for stream in [true, false] {
        let request = json!({ "model": "asked:for", "prompt": "Hi", "stream": stream });
        let (status, lines) = ask(&engine, "/api/generate", request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(lines, [json!({ "error": "too long" })]);
    }
}

#[tokio::test]
async fn every_refusal_is_a_text_as_ollama_sends_it() {
    let engine = engine().await;
    let image =
        json!({ "model": "asked:for", "prompt": "What is it?", "images": ["iVBORw0KGgo="] });
    let keep_alive = json!({ "model": "asked:for", "prompt": "Hi", "keep_alive": "soon" });
    for (route, request) in [
        ("/api/generate", &image),
        ("/api/generate", &keep_alive),
        (
            "/api/chat",
            &json!({ "model": "asked:for", "messages": [], "keep_alive": "soon" }),
        ),
    ] {
        let (status, lines) = ask(&engine, route, request.clone()).await;
        assert!(status.is_client_error(), "{request}: {status}");
        assert!(lines[0]["error"].is_string(), "{request}: {lines:?}");
    }
}

#[tokio::test]
async fn an_error_within_a_stream_is_its_last_line() {
    let engine = MockServer::start().await;
    let stream = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
        "data: {\"error\":{\"message\":\"out of memory\"}}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string(stream))
        .mount(&engine)
        .await;
    let request = json!({ "model": "asked:for", "prompt": "Hi" });
    let (_, lines) = ask(&engine, "/api/generate", request).await;
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["response"], "Hel");
    assert_eq!(lines[1], json!({ "error": "out of memory" }));
}
