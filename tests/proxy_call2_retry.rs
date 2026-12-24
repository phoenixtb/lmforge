//! Integration test for QUALITY-PLAN-2026-09 §1.1 — Call-2 transport-error
//! retry + guaranteed terminal `finish_reason`.
//!
//! Exercises `proxy_stream_with_thinking_budget` directly (no live engine
//! required) against a hand-rolled raw-TCP harness that:
//!   - answers the first connection (Call-1) with a valid SSE stream that
//!     exhausts the thinking budget (`finish_reason: "length"`), forcing the
//!     orchestrator into Call-2;
//!   - drops the next one or two connections (Call-2 and its retry) without
//!     writing a response, reproducing the transport-level failure observed
//!     live: think_bench 2026-09-07, `qwen3.5:4b:6bit`/`seq_next`/think=on r2,
//!     and the Windows E2E of 2026-12-25 (TC-E13).
//!
//! Asserts that one dropped connection is recovered, and that after two the
//! client still gets a clear end: a terminal chunk with a non-null
//! `finish_reason` when streaming, a 502 error object otherwise.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const CALL1_BUDGET_EXHAUSTED: &str = concat!(
    "data: {\"id\":\"cmpl-test-1\",\"model\":\"test-model\",",
    "\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"thinking...\"},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"cmpl-test-1\",\"model\":\"test-model\",",
    "\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
    "data: [DONE]\n\n"
);

const CALL2_ANSWER: &str = concat!(
    "data: {\"id\":\"cmpl-test-2\",\"model\":\"test-model\",",
    "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"five cents\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n"
);

/// Spawns a raw TCP server on 127.0.0.1 (OS-assigned port) that:
///   - chat request #0 (Call-1): responds with a valid SSE stream ending
///     `finish_reason: "length"` (budget exhausted → triggers Call-2).
///   - the next `failures` chat requests: dropped without any response bytes —
///     reqwest surfaces this as a transport error on `.send()`.
///   - every later chat request: responds with an answer.
///   - anything else: 404.
async fn spawn_harness(failures: usize) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let conn_count = Arc::new(AtomicUsize::new(0));

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let conn_count = conn_count.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let read = tokio::time::timeout(Duration::from_millis(200), socket.read(&mut buf));
                let n = read.await.ok().and_then(Result::ok).unwrap_or(0);
                if !buf[..n].starts_with(b"POST /v1/chat/completions HTTP") {
                    // Context and prompt-length queries: not supported here.
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
                let idx = conn_count.fetch_add(1, Ordering::SeqCst);
                let sse_body = match idx {
                    0 => CALL1_BUDGET_EXHAUSTED,
                    n if n <= failures => return, // dropped: transport failure
                    _ => CALL2_ANSWER,
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    sse_body.len(),
                    sse_body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    port
}

/// Parse an SSE byte stream into the list of parsed JSON `data:` payloads
/// (skipping `[DONE]` and raw error lines that aren't JSON).
fn parse_sse_json_events(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .filter_map(|d| serde_json::from_str::<serde_json::Value>(d).ok())
        .collect()
}

#[tokio::test]
async fn call2_transport_error_after_retry_still_emits_terminal_finish_reason() {
    let port = spawn_harness(2).await;
    let client = lmforge::server::proxy::build_proxy_client();

    let original_body = serde_json::json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 100,
        "thinking_budget": 16,
        "stream": true
    });

    let started = std::time::Instant::now();
    let result = lmforge::server::proxy::proxy_stream_with_thinking_budget(
        &client,
        port,
        "/v1/chat/completions",
        original_body,
        /* original_max_tokens */ 100,
        /* thinking_budget */ 16,
        /* stream_reasoning_deltas */ false,
        /* inline_think */ true,
    )
    .await;

    // Call-1 succeeded, so the orchestrator must still return an Ok stream —
    // the Call-2 failure surfaces *inside* the SSE stream, not as an HTTP
    // error to the caller.
    let body =
        result.expect("Call-1 succeeded; streaming body must be Ok even though Call-2 fails");
    let bytes = axum::body::to_bytes(body, 10 * 1024 * 1024).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).expect("stream must be valid UTF-8");

    // Sanity: the retry actually happened (200ms backoff), not an instant fail.
    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "expected the single 200ms retry backoff to have elapsed, took {:?}",
        started.elapsed()
    );

    assert!(
        text.contains("[DONE]"),
        "stream must end with [DONE]: {text}"
    );
    assert!(
        text.contains("Call-2 failed"),
        "expected the Call-2 error object to be surfaced: {text}"
    );

    let events = parse_sse_json_events(&text);
    let terminal = events.iter().find(|v| {
        v["choices"][0]["finish_reason"]
            .as_str()
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    });
    assert!(
        terminal.is_some(),
        "expected a terminal chunk with non-null finish_reason before [DONE]; got events: {events:#?}\nfull stream: {text}"
    );
    assert_eq!(
        terminal.unwrap()["choices"][0]["finish_reason"],
        "length",
        "reasoning was produced and the budget was consumed — finish_reason must be \"length\", not a silent blank"
    );

    // [DONE] must be the very last frame, after the terminal chunk.
    let done_pos = text.rfind("data: [DONE]").unwrap();
    let terminal_pos = text.rfind("\"finish_reason\":\"length\"").unwrap();
    assert!(
        terminal_pos < done_pos,
        "terminal finish_reason chunk must appear before [DONE]"
    );
}

async fn ask_without_streaming(port: u16) -> Result<(u16, String), (u16, String)> {
    lmforge::server::proxy::proxy_nonstream_with_thinking_budget(
        &lmforge::server::proxy::build_proxy_client(),
        port,
        "/v1/chat/completions",
        serde_json::json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 100,
            "thinking_budget": 16
        }),
        /* original_max_tokens */ 100,
        /* thinking_budget */ 16,
        /* inline_think */ true,
    )
    .await
}

#[tokio::test]
async fn non_streaming_call2_answers_after_one_dropped_connection() {
    let (status, body) = ask_without_streaming(spawn_harness(1).await)
        .await
        .expect("one dropped connection must not fail the request");
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["choices"][0]["message"]["content"], "five cents");
    assert_eq!(
        body["choices"][0]["message"]["reasoning_content"],
        "thinking..."
    );
}

#[tokio::test]
async fn non_streaming_call2_reports_an_error_object_after_two_dropped_connections() {
    let (status, body) = ask_without_streaming(spawn_harness(2).await)
        .await
        .expect_err("both attempts were dropped");
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status, 502);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Call-2 failed"),
        "{body}"
    );
}
