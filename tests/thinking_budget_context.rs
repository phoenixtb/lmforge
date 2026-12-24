//! The thinking pipeline on a small context: it must leave room for the answer.
//!
//! The stub engine counts like llama-server: thinking uses every token it is
//! given, and a request whose prompt exceeds the context is refused with the
//! error b9861 sends. Regression test for TC-E13 on CPU loads (context 2048,
//! default thinking budget 2048), Linux E2E 2026-12-25.

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

const PROMPT_TOKENS: u64 = 42;
/// Tokens Call-2 needs on top of prompt and reasoning (the `<think>` tags).
const WRAPPER_TOKENS: u64 = 6;

async fn props(State(context): State<u64>) -> Json<Value> {
    Json(json!({"default_generation_settings": {"n_ctx": context}}))
}

async fn input_tokens() -> Json<Value> {
    Json(json!({"input_tokens": PROMPT_TOKENS}))
}

fn sse(delta: Value, finish_reason: &str) -> Response {
    let chunk = json!({"id": "c", "model": "m",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n").into_response()
}

async fn chat(State(context): State<u64>, Json(body): Json<Value>) -> Response {
    let max_tokens = body["max_tokens"].as_u64().unwrap();
    let last = body["messages"].as_array().unwrap().last().unwrap();
    if last["role"] == "user" {
        // Call-1: one word per token, until the budget or the context is used up.
        let thought = "t ".repeat(max_tokens.min(context - PROMPT_TOKENS) as usize);
        return sse(json!({"reasoning_content": thought}), "length");
    }
    let reasoning = last["content"].as_str().unwrap().split_whitespace().count() as u64;
    let prompt = PROMPT_TOKENS + reasoning + WRAPPER_TOKENS;
    if prompt + 1 > context {
        let error = json!({"error": {"code": 400, "type": "exceed_context_size_error",
            "message": format!("request ({prompt} tokens) exceeds the available context size ({context} tokens), try increasing it")}});
        return (StatusCode::BAD_REQUEST, Json(error)).into_response();
    }
    sse(json!({"content": "five cents"}), "stop")
}

async fn spawn_engine(context: u64) -> u16 {
    let app = Router::new()
        .route("/props", get(props))
        .route("/v1/chat/completions/input_tokens", post(input_tokens))
        .route("/v1/chat/completions", post(chat))
        .with_state(context);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

fn request() -> Value {
    json!({"model": "m", "max_tokens": 512,
        "messages": [{"role": "user", "content": "How much is the ball?"}]})
}

async fn ask(port: u16) -> Value {
    let (status, body) = lmforge::server::proxy::proxy_nonstream_with_thinking_budget(
        &lmforge::server::proxy::build_proxy_client(),
        port,
        "/v1/chat/completions",
        request(),
        /* original_max_tokens */ 512,
        /* thinking_budget */ 2048,
        /* inline_think */ true,
    )
    .await
    .expect("the answer must fit");
    assert_eq!(status, 200);
    serde_json::from_str::<Value>(&body).unwrap()["choices"][0]["message"].clone()
}

fn thinking_tokens(message: &Value) -> usize {
    let reasoning = message["reasoning_content"].as_str().unwrap();
    reasoning.split_whitespace().count()
}

#[tokio::test]
async fn thinking_that_would_fill_a_small_context_still_gets_an_answer() {
    let message = ask(spawn_engine(2048).await).await;
    assert_eq!(message["content"], "five cents");
    assert!(thinking_tokens(&message) > 1800, "most of it is still used");
}

#[tokio::test]
async fn thinking_that_would_fill_a_small_context_still_gets_an_answer_when_streaming() {
    let body = lmforge::server::proxy::proxy_stream_with_thinking_budget(
        &lmforge::server::proxy::build_proxy_client(),
        spawn_engine(2048).await,
        "/v1/chat/completions",
        request(),
        /* original_max_tokens */ 512,
        /* thinking_budget */ 2048,
        /* stream_reasoning_deltas */ false,
        /* inline_think */ true,
    )
    .await
    .unwrap();
    let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("five cents"), "{text}");
    assert!(!text.contains("exceed_context_size_error"), "{text}");
}

#[tokio::test]
async fn a_large_context_keeps_the_whole_thinking_budget() {
    let message = ask(spawn_engine(32768).await).await;
    assert_eq!(thinking_tokens(&message), 2048);
}
