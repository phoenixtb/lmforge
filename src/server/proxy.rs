use anyhow::Result;
use async_stream::stream;
use axum::body::Body;
use bytes::Bytes;
use futures::StreamExt;
use reqwest::Client;
use tracing::{debug, error, info, warn};

use crate::server::thinking::ThinkSplitter;

/// Longest a non-streaming request may take, thinking included.
pub const NON_STREAM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Longest the thinking phase of a non-streaming chat may take. On a machine
/// without a GPU the token budget alone can take minutes; stopping here leaves
/// time for the answer (Windows E2E 2026-12-25: 504 with nothing to show).
const THINKING_TIME_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);

/// Shared HTTP client for proxying to the engine backend
pub fn build_proxy_client() -> Client {
    crate::util::net::local_client()
        .timeout(NON_STREAM_TIMEOUT)
        .pool_max_idle_per_host(10)
        // llama-server (cpp-httplib) drops idle keep-alive sockets after 5 s;
        // reusing one it already closed fails the send. Expire ours first.
        .pool_idle_timeout(std::time::Duration::from_secs(3))
        .build()
        .expect("Failed to build proxy HTTP client")
}

/// Whether an engine error body (or its bare message) says the input can't fit
/// the loaded context or micro-batch. llama-server words this in several ways:
/// `input (N tokens) is too large to process…` and `…is larger than the max
/// context size…` as HTTP 500, and since b9861 also `request (N tokens) exceeds
/// the available context size…` as 400 `exceed_context_size_error`. The cause is
/// the caller's input, so handlers map them all to 400 `input_too_long`.
pub fn is_engine_input_too_long(body: &str) -> bool {
    let error_type = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"]["type"].as_str().map(str::to_string));
    if error_type.as_deref() == Some("exceed_context_size_error") {
        return true;
    }
    let message = engine_error_message(body);
    [
        "too large to process",
        "larger than the max context size",
        "exceeds the available context size",
    ]
    .iter()
    .any(|wording| message.contains(wording))
}

/// The `error.message` of an engine error body, or the raw body.
pub fn engine_error_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| body.to_string())
}

/// Proxy a non-streaming request to the engine backend
pub async fn proxy_request(
    client: &Client,
    engine_port: u16,
    path: &str,
    body: Bytes,
) -> Result<(u16, String), (u16, String)> {
    let url = format!("http://127.0.0.1:{}{}", engine_port, path);
    debug!(url = %url, body_len = body.len(), "Proxying request to engine");

    // Batch 2 §2.3 — wall-clock start for tok/s surfacing below. Cheap: one
    // Instant::now(), no extra I/O.
    let started = std::time::Instant::now();

    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| {
            error!(error = %e, "Failed to proxy to engine");
            (502u16, format!(r#"{{"error":{{"message":"Engine unavailable: {}","type":"server_error","param":null,"code":null}}}}"#, e))
        })?;

    let status = resp.status().as_u16();
    let text = resp.text().await.map_err(|e| {
        (502, format!(r#"{{"error":{{"message":"Failed to read engine response: {}","type":"server_error","param":null,"code":null}}}}"#, e))
    })?;

    if status >= 400 {
        warn!(status, "Engine returned error");
    }

    Ok((status, normalise_chat_response(text, started.elapsed())))
}

/// Normalise a raw engine non-streaming chat completion response to be
/// fully OpenAI API-spec compliant.
///
/// Engines (oMLX, llamacpp, etc.) sometimes include fields that the spec
/// says should be omitted when null, or omit fields the spec requires:
///
/// - **C1**: Strip `message.reasoning_content` when null (non-thinking responses
///   must not have this field — strict-schema clients like Pydantic reject it).
/// - **C2**: Strip `message.tool_calls` when null (same reason).
/// - **C3**: Add `logprobs: null` to each choice if the engine omits it.
/// - **C5**: Add `param: null, code: null` to `error` if present but incomplete.
///
/// Batch 2 §2.3 — also stamps `usage.tokens_per_second` (extension key,
/// `completion_tokens / wall_clock`) when the engine reported
/// `completion_tokens`, and logs the same figure via tracing. Non-streaming
/// has no meaningful TTFT (the client gets nothing until the full response
/// lands), so only tok/s is added here — see `proxy_stream` for the
/// streaming-path TTFT measurement. `usage` is a bare `serde_json::Value`
/// object throughout this codebase (no typed struct anywhere deserializes
/// chat responses — grepped for `deny_unknown_fields` and a typed `Usage`
/// struct, found neither), so an unrecognised extension key round-trips
/// fine through every client we forward to.
///
/// Passes unknown / non-parseable responses through unchanged.
pub fn normalise_chat_response(text: String, elapsed: std::time::Duration) -> String {
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return text; // Not JSON — pass through as-is
    };

    // C5: Normalise error object if present
    if let Some(err) = val.get_mut("error").and_then(|e| e.as_object_mut()) {
        err.entry("param").or_insert(serde_json::Value::Null);
        err.entry("code").or_insert(serde_json::Value::Null);
    }

    // Only normalise if this looks like a chat completion response
    let is_chat_completion = val
        .get("object")
        .and_then(|v| v.as_str())
        .map(|s| s == "chat.completion")
        .unwrap_or(false);

    if !is_chat_completion {
        return serde_json::to_string(&val).unwrap_or(text);
    }

    if let Some(choices) = val.get_mut("choices").and_then(|c| c.as_array_mut()) {
        for choice in choices.iter_mut() {
            // C3: ensure logprobs field is present
            if let Some(obj) = choice.as_object_mut() {
                obj.entry("logprobs").or_insert(serde_json::Value::Null);

                // C1, C2: strip null fields from message
                if let Some(msg) = obj.get_mut("message").and_then(|m| m.as_object_mut()) {
                    // C1: remove reasoning_content if null
                    if msg
                        .get("reasoning_content")
                        .map(|v| v.is_null())
                        .unwrap_or(false)
                    {
                        msg.remove("reasoning_content");
                    }
                    // C2: remove tool_calls if null
                    if msg.get("tool_calls").map(|v| v.is_null()).unwrap_or(false) {
                        msg.remove("tool_calls");
                    }
                    // ensure refusal is present (spec field)
                    msg.entry("refusal").or_insert(serde_json::Value::Null);
                }
            }
        }
    }

    // Batch 2 §2.3 — tok/s, "where cheap": we already have `usage` parsed
    // and `elapsed` from the caller, so stamping `tokens_per_second` onto it
    // costs nothing extra. Only added when the engine reported
    // `completion_tokens` > 0; a request that produced zero tokens (e.g. an
    // immediate error-as-200, or a pure tool-call round with tiny output)
    // has no meaningful rate.
    let secs = elapsed.as_secs_f64();
    if let Some(completion_tokens) = val
        .get("usage")
        .and_then(|u| u.get("completion_tokens"))
        .and_then(|v| v.as_u64())
        && completion_tokens > 0
        && secs > 0.0
    {
        let tokens_per_second = completion_tokens as f64 / secs;
        if let Some(usage) = val.get_mut("usage").and_then(|u| u.as_object_mut()) {
            usage.insert(
                "tokens_per_second".to_string(),
                serde_json::json!((tokens_per_second * 100.0).round() / 100.0),
            );
        }
        info!(
            completion_tokens,
            elapsed_ms = elapsed.as_millis(),
            tokens_per_second,
            "chat completion done (Batch2 §2.3 tok/s)"
        );
    }

    serde_json::to_string(&val).unwrap_or(text)
}

/// Minimum reasoning length (chars, trimmed) for the native-reasoning dedup
/// (Fix #1) to fire. Short strings risk false positives — a substantial verbatim
/// match between the whole reasoning and a content delta is the reliable signal
/// of oMLX's truncation echo.
const NATIVE_REASONING_DEDUP_MIN_CHARS: usize = 40;

/// Per-chunk idle timeout for engine SSE streams. If the engine stops sending
/// bytes for this long mid-stream (crash, stall — e.g. oMLX truncating its HTTP
/// response under load), stop waiting and close the stream instead of hanging
/// until the client gives up. Applies to the plain passthrough, and Call-1/Call-2
/// of the thinking orchestrator.
const STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// True when `content` is the oMLX truncation echo of `reasoning` (Fix #1):
/// a substantial, exact verbatim copy of the whole reasoning. Length-guarded to
/// avoid false positives on short strings; both are compared trimmed.
fn is_reasoning_echo(content: &str, reasoning: &str) -> bool {
    let r = reasoning.trim();
    !r.is_empty() && r.len() >= NATIVE_REASONING_DEDUP_MIN_CHARS && content.trim() == r
}

/// Proxy a streaming SSE request to the engine backend.
/// Returns an axum Body that streams SSE events.
pub async fn proxy_stream(
    client: &Client,
    engine_port: u16,
    path: &str,
    body: Bytes,
) -> Result<Body, (u16, String)> {
    let url = format!("http://127.0.0.1:{}{}", engine_port, path);
    debug!(url = %url, "Proxying streaming request to engine");

    // Batch 2 §2.3 — TTFT/tok-s "where cheap": this is the plain SSE
    // passthrough used by the majority of non-thinking chat traffic on both
    // the OpenAI and Ollama paths, so it's the highest-value single spot to
    // instrument. `started` anchors TTFT (time to first byte from the
    // engine) and total wall time; the model name is pulled from the
    // request body we already have in hand (no extra parsing cost — one
    // cheap lookup, not per-chunk).
    let started = std::time::Instant::now();
    let model_name = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(str::to_string))
        .unwrap_or_default();

    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| {
            error!(error = %e, "Failed to proxy stream to engine");
            (502u16, format!("{{\"error\":{{\"message\":\"Engine unavailable: {}\",\"type\":\"server_error\"}}}}", e))
        })?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err((status, text));
    }

    // Stream the response body through, bounded by a per-chunk idle timeout so a
    // stalled/crashed engine mid-stream closes the connection fast instead of
    // hanging the caller indefinitely.
    let mut upstream = resp.bytes_stream();
    let out = stream! {
        // Batch 2 §2.3 — best-effort completion-token proxy: count SSE
        // `data:` events carrying a non-empty `delta.content` (llama.cpp
        // emits one such event per generated token in the common case).
        // This is deliberately NOT a full per-chunk JSON re-parse of
        // everything forwarded — line-buffer + one `serde_json::from_str`
        // per complete SSE line, same cost class as the other SSE-parsing
        // helpers already in this file (e.g. `stream_call1_accumulate`).
        // Bytes are yielded unchanged either way — this never touches the
        // passthrough payload, only observes it.
        let mut ttft: Option<std::time::Duration> = None;
        let mut line_buf = String::new();
        let mut approx_completion_tokens: u64 = 0;
        let mut real_completion_tokens: Option<u64> = None;

        loop {
            match tokio::time::timeout(STREAM_IDLE_TIMEOUT, upstream.next()).await {
                Ok(Some(Ok(bytes))) => {
                    if ttft.is_none() {
                        ttft = Some(started.elapsed());
                        crate::server::metrics::observe_ttft(started.elapsed().as_secs_f64());
                    }
                    line_buf.push_str(&String::from_utf8_lossy(&bytes));
                    while let Some(nl) = line_buf.find('\n') {
                        let raw = line_buf[..nl].trim_end_matches('\r').to_string();
                        line_buf.drain(..=nl);
                        let Some(payload) = raw.strip_prefix("data: ") else { continue };
                        let payload = payload.trim();
                        if payload.is_empty() || payload == "[DONE]" {
                            continue;
                        }
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
                            continue;
                        };
                        // Prefer the engine's own count when it sent one
                        // (`stream_options.include_usage` on the final chunk) —
                        // exact beats approximate.
                        if let Some(n) = v
                            .get("usage")
                            .and_then(|u| u.get("completion_tokens"))
                            .and_then(|n| n.as_u64())
                        {
                            real_completion_tokens = Some(n);
                        } else if v
                            .get("choices")
                            .and_then(|c| c.as_array())
                            .and_then(|a| a.first())
                            .and_then(|c| c.get("delta"))
                            .and_then(|d| d.get("content"))
                            .and_then(|c| c.as_str())
                            .is_some_and(|s| !s.is_empty())
                        {
                            approx_completion_tokens += 1;
                        }
                    }
                    yield Ok::<Bytes, std::io::Error>(bytes);
                }
                Ok(Some(Err(e))) => {
                    error!(error = %e, "Error reading stream from engine");
                    yield Err(std::io::Error::other(e));
                    break;
                }
                Ok(None) => break,
                Err(_) => {
                    warn!(
                        idle_timeout_secs = STREAM_IDLE_TIMEOUT.as_secs(),
                        "engine stream idle-timeout — closing passthrough"
                    );
                    break;
                }
            }
        }

        let total = started.elapsed();
        let completion_tokens = real_completion_tokens.unwrap_or(approx_completion_tokens);
        let secs = total.as_secs_f64();
        let tokens_per_second = if completion_tokens > 0 && secs > 0.0 {
            Some(completion_tokens as f64 / secs)
        } else {
            None
        };
        info!(
            model = %model_name,
            ttft_ms = ttft.map(|d| d.as_millis()),
            total_ms = total.as_millis(),
            completion_tokens,
            completion_tokens_exact = real_completion_tokens.is_some(),
            tokens_per_second,
            "chat stream complete (Batch2 §2.3 TTFT/tok-s)"
        );
    };

    Ok(Body::from_stream(out))
}

/// For non-streaming callers that want thinking support:
/// force `stream: true` toward the engine, consume all SSE chunks, then
/// assemble a proper non-streaming response where `message.reasoning_content`
/// and `message.content` are correctly separated — exactly like DeepSeek's API.
///
/// This is the only reliable way to get separate reasoning_content on engines
/// (like oMLX) that may return `reasoning_content: null` in their own
/// non-streaming mode.
pub async fn proxy_request_assembling_stream(
    client: &Client,
    engine_port: u16,
    path: &str,
    body: Bytes,
) -> Result<(u16, String), (u16, String)> {
    // Patch body: force stream: true, and ask for the token counts, which engines
    // leave out of a stream otherwise.
    let mut body_val: serde_json::Value = serde_json::from_slice(&body).map_err(|e| {
        (
            400u16,
            format!(
                r#"{{"error":{{"message":"Invalid JSON: {}","type":"invalid_request_error","param":null,"code":null}}}}"#,
                e
            ),
        )
    })?;
    if let Some(obj) = body_val.as_object_mut() {
        obj.insert("stream".to_string(), serde_json::Value::Bool(true));
        obj.insert(
            "stream_options".to_string(),
            serde_json::json!({ "include_usage": true }),
        );
    }
    let patched = serde_json::to_vec(&body_val).map_err(|e| {
        (
            500u16,
            format!(
                r#"{{"error":{{"message":"JSON serialization failed: {}","type":"server_error","param":null,"code":null}}}}"#,
                e
            ),
        )
    })?;

    let url = format!("http://127.0.0.1:{}{}", engine_port, path);
    debug!(url = %url, "Assembling stream for non-streaming think request");

    // Batch 2 §2.3 — TTFT/tok-s: this function already assembles a `usage`
    // object below, so stamping both figures onto it is nearly free.
    let started = std::time::Instant::now();

    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(patched)
        .send()
        .await
        .map_err(|e| {
            error!(error = %e, "Failed to proxy think stream to engine");
            (
                502u16,
                format!(
                    r#"{{"error":{{"message":"Engine unavailable: {}","type":"server_error","param":null,"code":null}}}}"#,
                    e
                ),
            )
        })?;

    let status = resp.status().as_u16();
    if status >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err((status, text));
    }

    // Accumulate SSE chunks
    let mut stream = resp.bytes_stream();
    let mut buffer = String::new();
    let mut ttft: Option<std::time::Duration> = None;

    // Fields assembled from the stream
    let mut completion_id = String::new();
    let mut model_name = String::new();
    let mut created: u64 = 0;
    let mut reasoning_buf = String::new();
    let mut content_buf = String::new();
    let mut finish_reason: Option<String> = None;
    let mut prompt_tokens: u64 = 0;
    let mut completion_tokens: u64 = 0;

    // Tool-call accumulation.
    // Key = tool_call index (from delta.tool_calls[i].index).
    // Each entry: (id, type, function_name, arguments_buf).
    let mut tool_call_map: std::collections::BTreeMap<u64, (String, String, String, String)> =
        std::collections::BTreeMap::new();

    // Safety limits: abort if generation exceeds these bounds (guards against infinite loops)
    const MAX_DATA_LINES: usize = 4096;
    const MAX_TOTAL_BYTES: usize = 768 * 1024; // 768 KB
    let mut data_line_count: usize = 0;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| {
            (
                502u16,
                format!(
                    r#"{{"error":{{"message":"Stream read error: {}","type":"server_error","param":null,"code":null}}}}"#,
                    e
                ),
            )
        })?;
        if ttft.is_none() {
            ttft = Some(started.elapsed());
            crate::server::metrics::observe_ttft(started.elapsed().as_secs_f64());
        }
        buffer.push_str(&String::from_utf8_lossy(&bytes));

        // Process complete lines
        while let Some(newline_pos) = buffer.find('\n') {
            let line = buffer[..newline_pos].trim_end_matches('\r').to_string();
            buffer.drain(..=newline_pos);

            let data = match line.strip_prefix("data: ") {
                Some(d) => d.trim(),
                None => continue,
            };
            if data == "[DONE]" {
                break;
            }

            // Safety: abort if stream is unreasonably large (protects against infinite loops)
            data_line_count += 1;
            let total_accumulated = reasoning_buf.len() + content_buf.len();
            if data_line_count > MAX_DATA_LINES || total_accumulated > MAX_TOTAL_BYTES {
                warn!(
                    data_line_count,
                    total_accumulated,
                    "Stream safety limit reached — aborting (possible infinite thinking loop)"
                );
                return Err((
                    504u16,
                    r#"{"error":{"message":"Generation exceeded safety limits (possible infinite thinking loop)","type":"server_error","param":null,"code":null}}"#.to_string(),
                ));
            }

            let Ok(chunk_val) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };

            // Capture metadata from first meaningful chunk
            if completion_id.is_empty() {
                if let Some(id) = chunk_val.get("id").and_then(|v| v.as_str()) {
                    completion_id = id.to_string();
                }
                if let Some(m) = chunk_val.get("model").and_then(|v| v.as_str()) {
                    model_name = m.to_string();
                }
                if let Some(c) = chunk_val.get("created").and_then(|v| v.as_u64()) {
                    created = c;
                }
            }

            if let Some(choices) = chunk_val.get("choices").and_then(|c| c.as_array())
                && let Some(choice) = choices.first()
            {
                if let Some(delta) = choice.get("delta") {
                    // Accumulate reasoning and content
                    if let Some(r) = delta.get("reasoning_content").and_then(|v| v.as_str()) {
                        reasoning_buf.push_str(r);
                    }
                    if let Some(c) = delta.get("content").and_then(|v| v.as_str()) {
                        content_buf.push_str(c);
                    }

                    // Accumulate tool_calls deltas (C2)
                    // Each delta.tool_calls entry has: index, id (first chunk only),
                    // type (first chunk only), function.name (first chunk only),
                    // function.arguments (incremental).
                    if let Some(tc_arr) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                        for tc_delta in tc_arr {
                            let idx = tc_delta.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                            let entry = tool_call_map.entry(idx).or_insert_with(|| {
                                (
                                    String::new(), // id
                                    String::new(), // type
                                    String::new(), // function.name
                                    String::new(), // function.arguments
                                )
                            });
                            if let Some(id) = tc_delta.get("id").and_then(|v| v.as_str()) {
                                entry.0 = id.to_string();
                            }
                            if let Some(t) = tc_delta.get("type").and_then(|v| v.as_str()) {
                                entry.1 = t.to_string();
                            }
                            if let Some(func) = tc_delta.get("function") {
                                if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                                    entry.2 = name.to_string();
                                }
                                if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                                    entry.3.push_str(args);
                                }
                            }
                        }
                    }
                }
                if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
                    finish_reason = Some(fr.to_string());
                }
            }

            // Usage from final chunk
            if let Some(usage) = chunk_val.get("usage") {
                prompt_tokens = usage
                    .get("prompt_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(prompt_tokens);
                completion_tokens = usage
                    .get("completion_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(completion_tokens);
            }
        }
    }

    // If the engine emitted <think>...</think> tags inside delta.content rather than
    // using a separate delta.reasoning_content field (natural Qwen3/oMLX mode after
    // flag suppression), extract them now to correctly separate reasoning from answer.
    let (final_reasoning, mut final_content) =
        if reasoning_buf.is_empty() && content_buf.contains("<think>") {
            let (r, c) = crate::server::thinking::extract_think_tags(&content_buf);
            (r.unwrap_or_default(), c)
        } else {
            (reasoning_buf, content_buf)
        };

    // Fix #1 (ADR-007): native-reasoning oMLX models, on `finish=length`, emit
    // the reasoning_content deltas and then echo the *entire* reasoning once more
    // as a single `content` delta (r==c). That duplicate is not an answer — drop
    // it. Exact full-match on a substantial reasoning string guards against
    // false positives (a real answer never reproduces the whole reasoning verbatim);
    // natural `stop` separates correctly and is untouched.
    if finish_reason.as_deref() == Some("length")
        && is_reasoning_echo(&final_content, &final_reasoning)
    {
        debug!(
            reasoning_len = final_reasoning.len(),
            "Fix #1: dropping content that duplicates reasoning on finish=length"
        );
        final_content = String::new();
    }

    // Build validated tool_calls array (C2).
    // Safeguard: only include entries that have all required fields (id, type="function",
    // function.name non-empty, function.arguments valid JSON string). Drop any malformed entry.
    let tool_calls_val: serde_json::Value = {
        let valid: Vec<serde_json::Value> = tool_call_map
            .into_values()
            .filter_map(|(id, tc_type, name, args)| {
                // Safeguard: require all three identity fields
                if id.is_empty() || tc_type.is_empty() || name.is_empty() {
                    return None;
                }
                // Safeguard: arguments must be a valid JSON string (even if "{}")
                if args.is_empty() {
                    return None;
                }
                Some(serde_json::json!({
                    "id": id,
                    "type": tc_type,
                    "function": {
                        "name": name,
                        "arguments": args
                    }
                }))
            })
            .collect();

        if valid.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::Value::Array(valid)
        }
    };

    // Build the message object — only include optional fields when non-null/non-empty (C1/C2)
    let mut message = serde_json::json!({
        "role": "assistant",
        "content": if final_content.is_empty() && tool_calls_val.is_array() {
            // Tool-call responses have null content per OpenAI spec
            serde_json::Value::Null
        } else {
            serde_json::Value::String(final_content)
        },
        "refusal": serde_json::Value::Null
    });
    // C1: reasoning_content only when non-empty (omit null for non-thinking responses)
    if !final_reasoning.is_empty() {
        message["reasoning_content"] = serde_json::Value::String(final_reasoning);
    }
    // C2: tool_calls only when present and validated
    if !tool_calls_val.is_null() {
        message["tool_calls"] = tool_calls_val;
    }

    // Batch 2 §2.3 — TTFT/tok-s extension keys on the usage object we're
    // already building. `ttft_ms`/`tokens_per_second` are non-conflicting
    // additions to the OpenAI `usage` shape; every consumer in this
    // codebase treats `usage` as a bare `serde_json::Value` (no typed
    // struct, no `deny_unknown_fields`), and OpenAI-client SDKs tolerate
    // unknown JSON fields, so this can't break response parsing.
    let total_elapsed = started.elapsed();
    let tokens_per_second = if completion_tokens > 0 {
        let secs = total_elapsed.as_secs_f64();
        if secs > 0.0 {
            Some((completion_tokens as f64 / secs * 100.0).round() / 100.0)
        } else {
            None
        }
    } else {
        None
    };
    let mut usage = serde_json::json!({
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": prompt_tokens + completion_tokens
    });
    if let Some(usage_obj) = usage.as_object_mut() {
        if let Some(t) = ttft {
            usage_obj.insert(
                "ttft_ms".to_string(),
                serde_json::json!(t.as_millis() as u64),
            );
        }
        if let Some(tps) = tokens_per_second {
            usage_obj.insert("tokens_per_second".to_string(), serde_json::json!(tps));
        }
    }
    info!(
        model = %model_name,
        ttft_ms = ttft.map(|t| t.as_millis()),
        total_ms = total_elapsed.as_millis(),
        completion_tokens,
        tokens_per_second,
        "assembled-stream chat completion done (Batch2 §2.3 TTFT/tok-s)"
    );

    // Assemble non-streaming response (C3: logprobs field included)
    let assembled = serde_json::json!({
        "id": completion_id,
        "object": "chat.completion",
        "created": created,
        "model": model_name,
        "choices": [{
            "index": 0,
            "message": message,
            "logprobs": serde_json::Value::Null,
            "finish_reason": finish_reason.unwrap_or_else(|| "stop".to_string())
        }],
        "usage": usage
    });

    Ok((200, serde_json::to_string(&assembled).unwrap_or_default()))
}

/// Forward a GET request to the engine
pub async fn proxy_get(
    client: &Client,
    engine_port: u16,
    path: &str,
) -> Result<(u16, String), (u16, String)> {
    let url = format!("http://127.0.0.1:{}{}", engine_port, path);
    debug!(url = %url, "Proxying GET to engine");

    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| {
            (502u16, format!("{{\"error\":{{\"message\":\"Engine unavailable: {}\",\"type\":\"server_error\"}}}}", e))
        })?;

    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Ok((status, text))
}

// =============================================================================
// Two-call thinking budget proxy — Call 1 accumulate + Call 2 stream
// =============================================================================

/// Set `chat_template_kwargs.enable_thinking` on a request body object,
/// creating the `chat_template_kwargs` map if absent.
///
/// Call-1 of the budget orchestrator sets `true` to force oMLX to emit
/// `delta.reasoning_content` (quants like `qwen3.5:2b:4bit` produce no
/// reasoning otherwise). This is only safe because call-1 is hard-capped at
/// the thinking budget — `enable_thinking:true` is unbounded and loops without
/// a cap (see `thinking::apply_think_for_engine`). Call-2 sets `false`.
fn set_enable_thinking(obj: &mut serde_json::Map<String, serde_json::Value>, value: bool) {
    let kwargs = obj
        .entry("chat_template_kwargs")
        .or_insert_with(|| serde_json::json!({}));
    if let Some(map) = kwargs.as_object_mut() {
        map.insert(
            "enable_thinking".to_string(),
            serde_json::Value::Bool(value),
        );
    }
}

/// Build the body for Call 2 of the thinking-budget workflow.
///
/// The reasoning accumulated in Call 1 is fed back so the answer phase has
/// context, then `enable_thinking:false` stops the model re-entering `<think>`.
///
/// **How the reasoning is fed back is engine-specific** (`inline_think`):
///
/// - **llama.cpp / SGLang** (`inline_think = true`): append the reasoning as a
///   closed `<think>…</think>` **assistant** turn. These engines *continue* a
///   prefilled assistant turn, so they pick up after the reasoning and emit only
///   the answer.
///
/// - **oMLX** (`inline_think = false`): oMLX does **not** continue a prefilled
///   assistant turn — it *regenerates* it (documented in `thinking.rs`), which
///   makes it echo the whole reasoning back as the "answer" (reasoning == content,
///   the duplication bug). So instead we feed the reasoning back as a **user**
///   turn with an explicit instruction to give only the final answer. User turns
///   are not regenerated, so the model produces a fresh, concise answer.
fn build_call2_body(
    original_body: &serde_json::Value,
    reasoning_buf: &str,
    remaining_max_tokens: u32,
    inline_think: bool,
) -> serde_json::Value {
    let mut body2 = original_body.clone();
    let obj = body2.as_object_mut().expect("body must be an object");

    let call2_msg = if inline_think {
        // Continue the assistant turn (llama.cpp / SGLang).
        serde_json::json!({
            "role": "assistant",
            "content": format!("<think>{}</think>\n\n", reasoning_buf)
        })
    } else {
        // Feed reasoning back as a user directive (oMLX) — an assistant prefill
        // would be regenerated and echoed as the answer.
        serde_json::json!({
            "role": "user",
            "content": format!(
                "Here is your step-by-step reasoning so far:\n\n{}\n\nNow give ONLY your \
                 final answer, concisely. Do not repeat the reasoning.",
                reasoning_buf
            )
        })
    };
    if let Some(messages) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) {
        messages.push(call2_msg);
    }

    // Make the assistant-continuation contract explicit for the inline path.
    // b9351 engaged its prefill heuristic automatically on a trailing assistant
    // message; b9141+ exposes `continue_final_message` (vLLM-compatible, must
    // pair with `add_generation_prompt:false`), and b9861's template-handler
    // rework (llama.cpp #23089) rebuilds the prefill into the response unless
    // `echo:false`. Unknown fields are ignored by older builds, so this is
    // safe across both pins — without it, b9861 echoes the whole
    // `<think>…</think>` prefill back as answer content (playground leak,
    // 2026-07-06).
    if inline_think {
        obj.insert(
            "continue_final_message".to_string(),
            serde_json::Value::Bool(true),
        );
        obj.insert(
            "add_generation_prompt".to_string(),
            serde_json::Value::Bool(false),
        );
        obj.insert("echo".to_string(), serde_json::Value::Bool(false));
    }

    // Suppress further thinking — CRITICAL: without this the model re-enters <think>
    set_enable_thinking(obj, false);

    // Remaining token budget for the answer
    obj.insert(
        "max_tokens".to_string(),
        serde_json::Value::from(remaining_max_tokens),
    );

    // Always stream internally
    obj.insert("stream".to_string(), serde_json::Value::Bool(true));

    // Remove thinking_budget so engine doesn't see it
    obj.remove("thinking_budget");

    body2
}

/// Build a **plain answer** request body for the empty-Call-1 fallback.
///
/// When Call-1 produces neither reasoning nor content (engine evicted, errored,
/// or produced an empty stream), the orchestrator must not return a blank reply.
/// This re-issues the *original* messages — no synthetic reasoning prefill — with
/// `enable_thinking:false` and the full token budget, yielding a single normal
/// answer. See Fix #2 (ADR-007) and the orchestrator empty-guard call sites.
fn build_plain_answer_body(
    original_body: &serde_json::Value,
    max_tokens: u32,
) -> serde_json::Value {
    let mut body = original_body.clone();
    let obj = body.as_object_mut().expect("body must be an object");
    set_enable_thinking(obj, false);
    obj.insert(
        "max_tokens".to_string(),
        serde_json::Value::from(max_tokens),
    );
    obj.insert("stream".to_string(), serde_json::Value::Bool(true));
    obj.remove("thinking_budget");
    body
}

/// Smallest answer the pipeline asks for once the thinking budget is spent.
const MIN_ANSWER_TOKENS: u32 = 64;

/// Context the pipeline keeps free besides the answer: Call-2 wraps the
/// reasoning in `<think>` tags, and text can tokenize slightly differently when
/// it is sent back (E2E 2026-12-25: 6 tokens more).
const CALL2_OVERHEAD_TOKENS: u32 = 32;

/// Largest thinking budget that leaves room in the context for an answer.
fn thinking_budget_for_context(budget: u32, context: u32, prompt: u32) -> u32 {
    let room = context
        .saturating_sub(prompt)
        .saturating_sub(CALL2_OVERHEAD_TOKENS + MIN_ANSWER_TOKENS);
    budget.min(room.max(1))
}

/// Lower the thinking budget when the loaded context can't hold it.
///
/// Call-2 sends the prompt and the whole reasoning again. On a CPU load the
/// context (2048) is no larger than the default budget, so reasoning that used
/// all of it left no room and the engine rejected Call-2. An engine without
/// these llama-server endpoints keeps the budget as it is.
async fn fit_thinking_budget(
    client: &Client,
    engine_port: u16,
    body: &serde_json::Value,
    budget: u32,
) -> u32 {
    let base = format!("http://127.0.0.1:{engine_port}");
    let read = |request: reqwest::RequestBuilder| async {
        let resp = request
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .ok()?;
        resp.json::<serde_json::Value>().await.ok()
    };
    let (props, count) = tokio::join!(
        read(client.get(format!("{base}/props"))),
        read(
            client
                .post(format!("{base}/v1/chat/completions/input_tokens"))
                .json(body)
        ),
    );
    let context = props.and_then(|v| v["default_generation_settings"]["n_ctx"].as_u64());
    let prompt = count.and_then(|v| v["input_tokens"].as_u64());
    let (Some(context), Some(prompt)) = (context, prompt) else {
        debug!("Engine reports no context size or prompt length; thinking budget unchanged");
        return budget;
    };
    let clamp = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
    let fitted = thinking_budget_for_context(budget, clamp(context), clamp(prompt));
    if fitted < budget {
        info!(
            requested = budget,
            thinking_budget = fitted,
            context,
            prompt,
            "Thinking budget lowered to leave room for the answer"
        );
    }
    fitted
}

/// Send Call-2, retrying once after a short pause when the send itself fails.
///
/// Call-2 follows Call-1 within milliseconds, and the engine sometimes drops
/// that connection although it is healthy: the next request succeeds. Seen on
/// macOS (think_bench 2026-09-07) and on Windows (E2E 2026-12-25). By then the
/// thinking budget has been spent, so failing the request would waste it.
async fn send_call2(
    client: &Client,
    url: &str,
    body: Vec<u8>,
) -> reqwest::Result<reqwest::Response> {
    let send = |body: Vec<u8>| {
        client
            .post(url)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
    };
    match send(body.clone()).await {
        Ok(resp) => Ok(resp),
        Err(e) => {
            warn!(error = %e, "Call-2 request failed (attempt 1/2); retrying after 200ms backoff");
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            send(body).await
        }
    }
}

/// Build a terminal SSE chunk — empty `delta` + non-null `finish_reason` — as
/// raw `data: {...}\n\n` bytes ready to yield to the client.
///
/// Invariant (QUALITY-PLAN-2026-09 §1.1): the client must ALWAYS receive a
/// terminal chunk with a non-null `finish_reason` before `[DONE]`. This is
/// the codebase's own rule — the Call-1 natural-finish path below normalises
/// a missing marker to `"stop"` for exactly this reason. Extracted as its own
/// function so every place that needs to satisfy the invariant (Call-1
/// natural finish, Call-2 transport-error/non-success/stream-end) shares one
/// implementation, and so the invariant is unit-testable without a live
/// engine.
fn terminal_finish_chunk(completion_id: &str, model_name: &str, finish_reason: &str) -> Bytes {
    let chunk = serde_json::json!({
        "id": completion_id,
        "object": "chat.completion.chunk",
        "model": model_name,
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }]
    });
    Bytes::from(format!(
        "data: {}\n\n",
        serde_json::to_string(&chunk).unwrap_or_default()
    ))
}

/// Decide whether Call-1 already produced the final answer (so Call-2 and the
/// empty-guard are skipped).
///
/// - `Some("length")` → budget exhausted; the answer (if any) is incomplete →
///   run Call-2 / guards. Returns `false`.
/// - `Some(_)` (e.g. `"stop"`) → clean finish; Call-1 content is the answer →
///   `true`.
/// - `None` → engine omitted the marker. If content was streamed, treat it as a
///   sloppy-but-complete natural finish (`true`); if NOT, the stream ended/aborted
///   mid-reasoning with no answer → drop to the empty-guard path (`false`) so we
///   recover an answer instead of emitting a silent blank (Fix #2 invariant).
fn call1_finished_with_answer(finish_reason: Option<&str>, has_content: bool) -> bool {
    match finish_reason {
        Some("length") => false,
        Some(_) => true,
        None => has_content,
    }
}

/// What one call to the engine produced.
struct Collected {
    reasoning: String,
    content: String,
    id: String,
    model: String,
    finish_reason: Option<String>,
    /// The engine's token counts; `None` when it sent none, or was stopped before.
    usage: Option<serde_json::Value>,
}

impl Collected {
    /// This text as a whole chat completion.
    fn into_completion(self, finish_reason: String) -> String {
        let reasoning = Some(self.reasoning).filter(|reasoning| !reasoning.is_empty());
        let mut completion = serde_json::json!({
            "id": self.id,
            "object": "chat.completion",
            "model": self.model,
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "reasoning_content": reasoning,
                    "content": self.content,
                    "refusal": serde_json::Value::Null
                },
                "logprobs": serde_json::Value::Null,
                "finish_reason": finish_reason
            }]
        });
        if let Some(usage) = self.usage {
            completion["usage"] = usage;
        }
        completion.to_string()
    }
}

/// The token counts of an answer that took two calls: the prompt as the client
/// sent it, and everything generated. The second prompt repeats the thinking of
/// the first call, so it does not count. `None` when one call has no counts,
/// because half a sum would be wrong.
fn usage_of_both(
    first: Option<&serde_json::Value>,
    second: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    let (first, second) = (first?, second?);
    let prompt = first["prompt_tokens"].as_u64()?;
    let completion = first["completion_tokens"].as_u64()? + second["completion_tokens"].as_u64()?;
    Some(serde_json::json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": prompt + completion,
    }))
}

fn wants_usage(body: &serde_json::Value) -> bool {
    body["stream_options"]["include_usage"] == true
}

/// The last chunk of a stream whose client asked for token counts.
fn usage_chunk(id: &str, model: &str, usage: &serde_json::Value) -> Bytes {
    let chunk = serde_json::json!({
        "id": id,
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [],
        "usage": usage,
    });
    Bytes::from(format!("data: {chunk}\n\n"))
}

/// Consume Call 1's SSE stream:
///   - Accumulates `delta.reasoning_content` into a `reasoning_buf` string.
///   - If `stream_reasoning_deltas` is true AND a `tx` sender is provided,
///     live-forwards each reasoning SSE event as raw Bytes through the channel.
///   - `finish_reason == "length"` means the thinking budget was exhausted → trigger Call 2.
///   - Any other finish_reason (e.g. "stop") means the model finished naturally.
///   - With `thinking_time_limit`, thinking that is still going then ends as
///     `"length"`; returning drops the connection, which stops the engine.
async fn stream_call1_accumulate(
    resp: reqwest::Response,
    thinking_budget: u32,
    tx: Option<tokio::sync::mpsc::Sender<Bytes>>,
    inline_think: bool,
    thinking_time_limit: Option<std::time::Duration>,
) -> Result<Collected, String> {
    let _ = thinking_budget; // used by caller to compute remaining tokens
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut reasoning_buf = String::new();
    let mut content_buf = String::new();
    let mut completion_id = String::new();
    let mut model_name = String::new();
    let mut finish_reason: Option<String> = None;
    let mut usage = None;
    // For engines that embed reasoning as inline <think> tags (llama.cpp,
    // SGLang) we split it out of `content` ourselves.
    let mut splitter = crate::server::thinking::ThinkSplitter::default();

    // Build an SSE frame carrying a single delta field, forwarded live to the
    // client when stream_reasoning_deltas is on.
    let make_frame = |id: &str, model: &str, key: &str, text: &str| -> Bytes {
        let frame = serde_json::json!({
            "id": id,
            "object": "chat.completion.chunk",
            "model": model,
            "choices": [{ "index": 0, "delta": { key: text }, "finish_reason": null }]
        });
        Bytes::from(format!(
            "data: {}\n\n",
            serde_json::to_string(&frame).unwrap_or_default()
        ))
    };

    // Defense-in-depth limits. Call-1 is token-capped by max_tokens=budget, but
    // guard against an engine that ignores it (runaway loop) or stalls (dead
    // connection) — neither should hang or balloon the orchestrator.
    const CALL1_MAX_DATA_LINES: usize = 16384;
    const CALL1_MAX_TOTAL_BYTES: usize = 1024 * 1024; // 1 MB reasoning+content
    let mut data_line_count: usize = 0;
    let started = tokio::time::Instant::now();

    'outer: loop {
        // Only thinking is cut short: once the answer has begun, let it finish.
        if thinking_time_limit.is_some_and(|limit| started.elapsed() >= limit)
            && !reasoning_buf.is_empty()
            && content_buf.is_empty()
        {
            info!(
                elapsed_secs = started.elapsed().as_secs(),
                reasoning_len = reasoning_buf.len(),
                "Thinking time limit reached — asking for the answer now"
            );
            finish_reason = Some("length".to_string());
            break;
        }
        let next = match tokio::time::timeout(STREAM_IDLE_TIMEOUT, stream.next()).await {
            Ok(n) => n,
            Err(_) => {
                warn!(
                    idle_timeout_secs = STREAM_IDLE_TIMEOUT.as_secs(),
                    "Call-1 stream idle-timeout — stopping accumulation"
                );
                break;
            }
        };
        let Some(chunk) = next else { break };
        let bytes = match chunk {
            Ok(b) => b,
            Err(e) => {
                warn!(error = %e, "Error reading call-1 stream");
                break;
            }
        };
        buf.push_str(&String::from_utf8_lossy(&bytes));

        while let Some(nl) = buf.find('\n') {
            let line = buf[..nl].trim_end_matches('\r').to_string();
            buf.drain(..=nl);

            let data = match line.strip_prefix("data: ") {
                Some(d) => d.trim(),
                None => continue,
            };

            if data == "[DONE]" {
                break 'outer;
            }

            // Safety cap: stop on runaway generation (engine ignoring the budget).
            data_line_count += 1;
            if data_line_count > CALL1_MAX_DATA_LINES
                || reasoning_buf.len() + content_buf.len() > CALL1_MAX_TOTAL_BYTES
            {
                warn!(
                    data_line_count,
                    reasoning_len = reasoning_buf.len(),
                    content_len = content_buf.len(),
                    "Call-1 safety limit reached — stopping accumulation (possible runaway reasoning)"
                );
                // Treat as budget exhaustion so the orchestrator runs Call-2 and
                // still produces an answer instead of hanging.
                finish_reason = Some("length".to_string());
                break 'outer;
            }

            let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };

            // Capture metadata
            if completion_id.is_empty()
                && let Some(id) = val.get("id").and_then(|v| v.as_str())
            {
                completion_id = id.to_string();
            }
            if model_name.is_empty()
                && let Some(m) = val.get("model").and_then(|v| v.as_str())
            {
                model_name = m.to_string();
            }
            if let Some(counts) = val.get("usage").filter(|counts| counts.is_object()) {
                usage = Some(counts.clone());
            }

            if let Some(choices) = val.get("choices").and_then(|c| c.as_array())
                && let Some(choice) = choices.first()
            {
                // Capture finish_reason
                if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
                    finish_reason = Some(fr.to_string());
                }

                if let Some(delta) = choice.get("delta") {
                    if inline_think {
                        // llama.cpp / SGLang. Two wire formats, handle both:
                        //   • modern llama-server (--jinja default on, b9xxx):
                        //     parses reasoning itself and emits it as
                        //     `delta.reasoning_content` — same as oMLX.
                        //   • legacy builds / raw templates: inline
                        //     <think>…</think> tags inside `delta.content`,
                        //     split by the ThinkSplitter below.
                        if let Some(r) = delta.get("reasoning_content").and_then(|v| v.as_str())
                            && !r.is_empty()
                        {
                            reasoning_buf.push_str(r);
                            if let Some(ref tx) = tx
                                && tx
                                    .send(make_frame(
                                        &completion_id,
                                        &model_name,
                                        "reasoning_content",
                                        r,
                                    ))
                                    .await
                                    .is_err()
                            {
                                break;
                            }
                        }
                        if let Some(c) = delta.get("content").and_then(|v| v.as_str())
                            && !c.is_empty()
                        {
                            let (r, ans) = splitter.push(c);
                            if !r.is_empty() {
                                reasoning_buf.push_str(&r);
                                if let Some(ref tx) = tx
                                    && tx
                                        .send(make_frame(
                                            &completion_id,
                                            &model_name,
                                            "reasoning_content",
                                            &r,
                                        ))
                                        .await
                                        .is_err()
                                {
                                    break;
                                }
                            }
                            if !ans.is_empty() {
                                content_buf.push_str(&ans);
                                if let Some(ref tx) = tx
                                    && tx
                                        .send(make_frame(
                                            &completion_id,
                                            &model_name,
                                            "content",
                                            &ans,
                                        ))
                                        .await
                                        .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    } else {
                        // oMLX: native reasoning_content + content fields.
                        // Accumulate into buffers first, then forward the raw SSE
                        // line exactly ONCE — a single delta can carry both fields
                        // and we must not double-emit it.
                        let r_text = delta
                            .get("reasoning_content")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let c_text = delta.get("content").and_then(|v| v.as_str()).unwrap_or("");

                        if !r_text.is_empty() {
                            reasoning_buf.push_str(r_text);
                        }
                        if !c_text.is_empty() {
                            content_buf.push_str(c_text);
                        }

                        // Forward once if either field had data.
                        if (!r_text.is_empty() || !c_text.is_empty())
                            && let Some(ref tx) = tx
                        {
                            let sse_bytes = Bytes::from(format!("data: {}\n\n", data));
                            if tx.send(sse_bytes).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    // Flush any held-back inline-think fragment (e.g. unterminated <think> when
    // the budget was exhausted mid-reasoning).
    if inline_think {
        let (r, ans) = splitter.flush();
        if !r.is_empty() {
            reasoning_buf.push_str(&r);
            if let Some(ref tx) = tx {
                let _ = tx
                    .send(make_frame(
                        &completion_id,
                        &model_name,
                        "reasoning_content",
                        &r,
                    ))
                    .await;
            }
        }
        if !ans.is_empty() {
            content_buf.push_str(&ans);
            if let Some(ref tx) = tx {
                let _ = tx
                    .send(make_frame(&completion_id, &model_name, "content", &ans))
                    .await;
            }
        }
    }

    Ok(Collected {
        reasoning: reasoning_buf,
        content: content_buf,
        id: completion_id,
        model: model_name,
        finish_reason,
        usage,
    })
}

/// Streaming proxy for the two-call thinking-budget workflow.
///
/// # Flow
/// 1. POST Call 1 with the original body (thinking enabled). The model streams
///    reasoning tokens until the budget is exhausted (`finish_reason = "length"`)
///    or the model finishes naturally (`finish_reason = "stop"`).
/// 2. While Call 1 is running, live-forward reasoning/content SSE events to the
///    client via an internal MPSC channel (if `stream_reasoning_deltas = true`).
/// 3. If Call 1 finishes naturally (no budget exhaustion) → the call-1 content IS
///    the final answer; forward it and close the stream.
/// 4. If Call 1 exhausts the budget → accumulate the reasoning, POST Call 2 with
///    the closed `<think>…</think>` prefill. Stream Call 2's SSE events directly
///    to the client with per-event byte-count tracing for diagnostics.
#[allow(clippy::too_many_arguments)] // orchestrator fan-out params; grouping into a struct adds churn without clarity
pub async fn proxy_stream_with_thinking_budget(
    client: &Client,
    engine_port: u16,
    path: &str,
    original_body: serde_json::Value,
    original_max_tokens: u32,
    thinking_budget: u32,
    stream_reasoning_deltas: bool,
    inline_think: bool,
) -> Result<Body, (u16, String)> {
    let url = format!("http://127.0.0.1:{}{}", engine_port, path);
    debug!(url = %url, thinking_budget, stream_reasoning_deltas, "Starting two-call thinking budget stream");

    let thinking_budget = if inline_think {
        fit_thinking_budget(client, engine_port, &original_body, thinking_budget).await
    } else {
        thinking_budget
    };

    // Patch body for Call 1: cap max_tokens at the thinking budget
    let mut body1 = original_body.clone();
    if let Some(obj) = body1.as_object_mut() {
        obj.insert(
            "max_tokens".to_string(),
            serde_json::Value::from(thinking_budget),
        );
        obj.insert("stream".to_string(), serde_json::Value::Bool(true));
        obj.remove("thinking_budget");
        set_enable_thinking(obj, true);
    }

    let resp1 = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&body1).unwrap_or_default())
        .send()
        .await
        .map_err(|e| {
            error!(error = %e, "Call-1 engine request failed");
            (
                502u16,
                format!("{{\"error\":\"Engine unavailable: {}\"}}", e),
            )
        })?;

    if !resp1.status().is_success() {
        let status = resp1.status().as_u16();
        let text = resp1.text().await.unwrap_or_default();
        return Err((status, text));
    }

    // Channel: Call 1 accumulator task sends live SSE Bytes to the output stream
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Bytes>(256);
    let tx_opt = if stream_reasoning_deltas {
        Some(tx)
    } else {
        None
    };

    // Spawn Call 1 accumulator in background
    let call1_task = tokio::spawn(stream_call1_accumulate(
        resp1,
        thinking_budget,
        tx_opt,
        inline_think,
        None,
    ));

    let wants_usage = wants_usage(&original_body);
    let original_body_c = original_body.clone();
    let client = client.clone();
    let engine_port_owned = engine_port;
    let path_owned = path.to_string();

    let body_stream = stream! {
        // 1. Yield live reasoning/content chunks from Call 1 (if stream_reasoning_deltas=true)
        while let Some(chunk) = rx.recv().await {
            yield Ok::<Bytes, std::io::Error>(chunk);
        }

        // 2. Await Call 1 completion
        let call1_res = match call1_task.await {
            Ok(Ok(res)) => res,
            Ok(Err(e)) => {
                warn!(error = %e, "Call-1 accumulator returned error");
                yield Ok(Bytes::from("data: [DONE]\n\n"));
                return;
            }
            Err(e) => {
                warn!(error = %e, "Call-1 task panicked");
                yield Ok(Bytes::from("data: [DONE]\n\n"));
                return;
            }
        };

        let Collected {
            reasoning: reasoning_buf,
            content: content_buf_call1,
            id: completion_id,
            model: model_name,
            finish_reason,
            usage: call1_usage,
        } = call1_res;

        debug!(
            reasoning_len = reasoning_buf.len(),
            content_len = content_buf_call1.len(),
            finish_reason = ?finish_reason,
            "Call-1 accumulation complete"
        );

        // 3. Natural finish — Call-1 already produced the answer. Covers a clean
        //    finish (finish_reason != "length") and the sloppy-but-complete case
        //    where the engine omitted finish_reason but streamed content. A missing
        //    marker with NO content is abnormal (mid-stream abort / engine error)
        //    and drops to the empty-guard path below so we recover an answer rather
        //    than emit a silent blank.
        if call1_finished_with_answer(finish_reason.as_deref(), !content_buf_call1.is_empty()) {
            // Content was already streamed live if stream_reasoning_deltas=true.
            // If not, emit the buffered content now.
            if !stream_reasoning_deltas && !content_buf_call1.is_empty() {
                let chunk = serde_json::json!({
                    "id": completion_id,
                    "object": "chat.completion.chunk",
                    "model": model_name,
                    "choices": [{
                        "index": 0,
                        "delta": { "content": content_buf_call1 },
                        "finish_reason": null
                    }]
                });
                yield Ok(Bytes::from(format!("data: {}\n\n", serde_json::to_string(&chunk).unwrap_or_default())));
            }
            // Normalise a missing marker to "stop" so clients never see a null
            // finish_reason on the terminal chunk.
            let fr_out = finish_reason.clone().unwrap_or_else(|| "stop".to_string());
            yield Ok(terminal_finish_chunk(&completion_id, &model_name, &fr_out));
            if let Some(usage) = call1_usage.as_ref().filter(|_| wants_usage) {
                yield Ok(usage_chunk(&completion_id, &model_name, usage));
            }
            yield Ok(Bytes::from("data: [DONE]\n\n"));
            return;
        }

        // 4. Budget exhausted — execute the second call.
        //
        //    Three sub-cases (Fix #2, empty-guard — never emit a silent blank):
        //      a. reasoning present            → Call-2 (reasoning prefill + answer)
        //      b. reasoning empty, content present
        //                                      → emit the content as the answer, done
        //      c. reasoning empty, content empty (engine evicted/errored/empty)
        //                                      → plain-answer fallback (original
        //                                        messages, enable_thinking:false).
        //                                        If that ALSO yields nothing, a
        //                                        structured error frame is emitted.

        // Sub-case (b): Call-1 emitted a direct answer without structured reasoning.
        if reasoning_buf.is_empty() && !content_buf_call1.is_empty() {
            debug!("Call-1 budget exhausted, no reasoning but content present; emitting content");
            if !stream_reasoning_deltas {
                let chunk = serde_json::json!({
                    "id": completion_id,
                    "object": "chat.completion.chunk",
                    "model": model_name,
                    "choices": [{ "index": 0, "delta": { "content": content_buf_call1 }, "finish_reason": null }]
                });
                yield Ok(Bytes::from(format!("data: {}\n\n", serde_json::to_string(&chunk).unwrap_or_default())));
            }
            yield Ok(terminal_finish_chunk(&completion_id, &model_name, "length"));
            if let Some(usage) = call1_usage.as_ref().filter(|_| wants_usage) {
                yield Ok(usage_chunk(&completion_id, &model_name, usage));
            }
            yield Ok(Bytes::from("data: [DONE]\n\n"));
            return;
        }

        // Sub-cases (a) and (c): build the second-call body.
        let is_fallback = reasoning_buf.is_empty();
        let (body2, remaining) = if is_fallback {
            warn!("Call-1 produced neither reasoning nor content; issuing plain-answer fallback (Fix #2)");
            (build_plain_answer_body(&original_body_c, original_max_tokens), original_max_tokens)
        } else {
            let remaining = original_max_tokens.saturating_sub(thinking_budget).max(MIN_ANSWER_TOKENS);
            info!(
                thinking_budget,
                reasoning_len = reasoning_buf.len(),
                remaining_tokens = remaining,
                "Call-1 budget exhausted; executing Call-2"
            );
            (build_call2_body(&original_body_c, &reasoning_buf, remaining, inline_think), remaining)
        };

        // Emit a status event so clients can show a "Generating answer…" indicator
        // during the Call 2 KV-cache prefill gap. Standard OpenAI clients ignore
        // the `lmforge` extension field — this is fully backward-compatible.
        let prefill_status = serde_json::json!({
            "id": completion_id,
            "object": "chat.completion.chunk",
            "model": model_name,
            "choices": [{ "index": 0, "delta": {}, "finish_reason": null }],
            "lmforge": {
                "status": if is_fallback { "answer_fallback" } else { "call2_prefill" },
                "reasoning_len": reasoning_buf.len(),
                "remaining_tokens": remaining
            }
        });
        yield Ok::<Bytes, std::io::Error>(Bytes::from(format!(
            "data: {}\n\n",
            serde_json::to_string(&prefill_status).unwrap_or_default()
        )));

        let call2_body_bytes = serde_json::to_vec(&body2).unwrap_or_default();
        let call2_url = format!("http://127.0.0.1:{}{}", engine_port_owned, path_owned);

        let resp2_result = send_call2(&client, &call2_url, call2_body_bytes).await;

        let resp2 = match resp2_result {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, "Call-2 engine request failed after retry");
                let err = serde_json::json!({"error": {"message": format!("Call-2 failed: {}", e), "type": "server_error"}});
                yield Ok::<Bytes, std::io::Error>(Bytes::from(format!("data: {}\n\n", serde_json::to_string(&err).unwrap_or_default())));
                // Invariant (§1.1): still emit a terminal chunk before [DONE].
                // finish_reason="length" — reasoning was produced and the budget
                // was consumed, so this is a truncated-but-real generation, not a
                // clean stop (mirrors sub-case (b)'s marker above).
                yield Ok(terminal_finish_chunk(&completion_id, &model_name, "length"));
                yield Ok(Bytes::from("data: [DONE]\n\n"));
                return;
            }
        };

        if !resp2.status().is_success() {
            let status = resp2.status().as_u16();
            let err_text = resp2.text().await.unwrap_or_default();
            warn!(status, error = %err_text, "Call-2 returned error status");
            yield Ok(Bytes::from(format!("data: {}\n\n", err_text)));
            yield Ok(terminal_finish_chunk(&completion_id, &model_name, "length"));
            yield Ok(Bytes::from("data: [DONE]\n\n"));
            return;
        }

        // Stream Call 2 directly — DIAGNOSTIC: log exact byte count for every SSE event
        let mut call2_stream = resp2.bytes_stream();
        let completion_id_inner = completion_id.clone();
        let model_name_inner = model_name.clone();
        let mut inner_buf = String::new();
        let mut call2_event_count: usize = 0;
        // Track whether the second call produced any answer content. Used by the
        // plain-answer fallback (Fix #2) to emit a structured error instead of a
        // silent empty stream when even the fallback yields nothing.
        let mut saw_content = false;
        // Call-2 content must reach the client as ANSWER ONLY. Depending on the
        // engine build, the response may carry the echoed `<think>…</think>`
        // prefill (b9861 rebuilds the partial assistant message) or a fresh
        // re-think despite enable_thinking:false. Split tags out of content and
        // DROP the reasoning side — Call-1 already streamed the real reasoning,
        // so forwarding it again duplicates the think panel; leaking it raw
        // corrupts the answer. Mirrors the non-stream path, which has always
        // routed Call-2 through the splitter and discarded its reasoning.
        let mut call2_splitter = ThinkSplitter::default();
        let mut call2_dropped_reasoning: usize = 0;
        // Tracks whether the engine itself sent a chunk carrying a non-null
        // finish_reason (forwarded verbatim below). If the stream ends — via
        // [DONE] or otherwise — without one ever arriving, the invariant
        // (§1.1: always a terminal chunk before [DONE]) requires synthesising
        // one, mirroring the Call-1 natural-finish normalisation above.
        let mut call2_finish_reason: Option<String> = None;
        let mut call2_usage = None;

        loop {
            let next = match tokio::time::timeout(STREAM_IDLE_TIMEOUT, call2_stream.next()).await {
                Ok(n) => n,
                Err(_) => {
                    warn!(
                        idle_timeout_secs = STREAM_IDLE_TIMEOUT.as_secs(),
                        "Call-2 stream idle-timeout — stopping (engine stalled)"
                    );
                    break;
                }
            };
            let Some(chunk) = next else { break };
            let bytes = match chunk {
                Ok(b) => b,
                Err(e) => {
                    warn!(error = %e, "Error reading call-2 stream");
                    break;
                }
            };
            inner_buf.push_str(&String::from_utf8_lossy(&bytes));

            while let Some(nl) = inner_buf.find('\n') {
                let line = inner_buf[..nl].trim_end_matches('\r').to_string();
                inner_buf.drain(..=nl);

                let data = match line.strip_prefix("data: ") {
                    Some(d) => d.trim(),
                    None => continue,
                };

                if data == "[DONE]" {
                    info!(call2_total_events = call2_event_count, "Call-2 stream complete (received [DONE])");
                    // Flush any held-back splitter fragment as answer content.
                    let (flush_r, flush_a) = call2_splitter.flush();
                    call2_dropped_reasoning += flush_r.len();
                    if !flush_a.is_empty() {
                        saw_content = true;
                        let chunk = serde_json::json!({
                            "id": completion_id_inner,
                            "object": "chat.completion.chunk",
                            "model": model_name_inner,
                            "choices": [{ "index": 0, "delta": { "content": flush_a }, "finish_reason": null }]
                        });
                        yield Ok(Bytes::from(format!("data: {}\n\n", serde_json::to_string(&chunk).unwrap_or_default())));
                    }
                    if call2_dropped_reasoning > 0 {
                        debug!(dropped_bytes = call2_dropped_reasoning, "Call-2 emitted reasoning (echoed prefill or re-think) — dropped, answer-only forwarded");
                    }
                    if is_fallback && !saw_content {
                        // Fallback also produced nothing — surface a structured error
                        // rather than a blank reply (Fix #2 invariant).
                        let err = serde_json::json!({"error": {"message": "Model produced no output (reasoning and answer both empty)", "type": "server_error"}});
                        yield Ok(Bytes::from(format!("data: {}\n\n", serde_json::to_string(&err).unwrap_or_default())));
                    }
                    // Invariant (§1.1): synthesise a terminal chunk if the engine
                    // never sent one — the engine's own finish_reason (if any) was
                    // already forwarded verbatim above.
                    if call2_finish_reason.is_none() {
                        yield Ok(terminal_finish_chunk(&completion_id_inner, &model_name_inner, "stop"));
                    }
                    let usage = usage_of_both(call1_usage.as_ref(), call2_usage.as_ref());
                    if let Some(usage) = usage.filter(|_| wants_usage) {
                        yield Ok(usage_chunk(&completion_id_inner, &model_name_inner, &usage));
                    }
                    yield Ok::<Bytes, std::io::Error>(Bytes::from("data: [DONE]\n\n"));
                    return;
                }

                // Rewrite completion_id/model to match call-1, and sanitise the
                // delta: think-tags split out of content (answer side kept),
                // reasoning_content dropped (Call-1 already streamed it).
                let sse_payload = if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(data) {
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("id".to_string(), serde_json::Value::String(completion_id_inner.clone()));
                        obj.insert("model".to_string(), serde_json::Value::String(model_name_inner.clone()));
                        // These are the counts of this call only; the sum follows at the end.
                        if let Some(usage) = obj.remove("usage").filter(|usage| usage.is_object()) {
                            call2_usage = Some(usage);
                            if val["choices"].as_array().is_none_or(Vec::is_empty) {
                                continue;
                            }
                        }
                    }
                    let mut delta_emptied = false;
                    if let Some(choices) = val.get_mut("choices").and_then(|c| c.as_array_mut())
                        && let Some(choice) = choices.first_mut()
                    {
                        let has_finish = choice.get("finish_reason").is_some_and(|f| !f.is_null());
                        if has_finish {
                            call2_finish_reason = choice
                                .get("finish_reason")
                                .and_then(|f| f.as_str())
                                .map(String::from);
                        }
                        if let Some(delta) = choice.get_mut("delta").and_then(|d| d.as_object_mut()) {
                            if let Some(r) = delta.remove("reasoning_content")
                                && let Some(s) = r.as_str()
                            {
                                call2_dropped_reasoning += s.len();
                            }
                            if let Some(content_val) = delta.remove("content") {
                                let (r, ans) = call2_splitter.push(content_val.as_str().unwrap_or(""));
                                call2_dropped_reasoning += r.len();
                                if !ans.is_empty() {
                                    saw_content = true;
                                    delta.insert("content".to_string(), serde_json::Value::String(ans));
                                } else if delta.is_empty() && !has_finish {
                                    // Delta reduced to nothing and carries no
                                    // finish marker — skip the frame entirely.
                                    delta_emptied = true;
                                }
                            }
                        }
                    }
                    if delta_emptied {
                        continue;
                    }
                    format!("data: {}\n\n", serde_json::to_string(&val).unwrap_or_default())
                } else {
                    format!("data: {}\n\n", data)
                };

                call2_event_count += 1;
                // DIAGNOSTIC: every single SSE event from Call 2 is logged with its exact size.
                // If we see call2_event_count=1 with a large payload in the logs, the dump is
                // happening inside mlx_lm itself. If we see many events here but the client still
                // receives a single chunk, the dump is happening downstream (HTTP layer, axum, etc).
                info!(
                    call2_event_n = call2_event_count,
                    payload_bytes = sse_payload.len(),
                    "call2 SSE event yielded"
                );

                yield Ok::<Bytes, std::io::Error>(Bytes::from(sse_payload));
            }
        }

        info!(call2_total_events = call2_event_count, "Call-2 stream ended (no [DONE] received)");
        // Abnormal end (no [DONE]) — still flush the splitter so a held-back
        // fragment isn't swallowed.
        let (flush_r, flush_a) = call2_splitter.flush();
        call2_dropped_reasoning += flush_r.len();
        if !flush_a.is_empty() {
            saw_content = true;
            let chunk = serde_json::json!({
                "id": completion_id_inner,
                "object": "chat.completion.chunk",
                "model": model_name_inner,
                "choices": [{ "index": 0, "delta": { "content": flush_a }, "finish_reason": null }]
            });
            yield Ok(Bytes::from(format!("data: {}\n\n", serde_json::to_string(&chunk).unwrap_or_default())));
        }
        if call2_dropped_reasoning > 0 {
            debug!(dropped_bytes = call2_dropped_reasoning, "Call-2 emitted reasoning (echoed prefill or re-think) — dropped, answer-only forwarded");
        }
        if is_fallback && !saw_content {
            let err = serde_json::json!({"error": {"message": "Model produced no output (reasoning and answer both empty)", "type": "server_error"}});
            yield Ok(Bytes::from(format!("data: {}\n\n", serde_json::to_string(&err).unwrap_or_default())));
        }
        // Invariant (§1.1): the stream ended without [DONE] (idle-timeout,
        // dropped connection, read error — see the `break`s above). Same rule
        // applies: never let the client fall through to a close with no
        // terminal finish_reason.
        if call2_finish_reason.is_none() {
            yield Ok(terminal_finish_chunk(&completion_id_inner, &model_name_inner, "stop"));
        }
        yield Ok::<Bytes, std::io::Error>(Bytes::from("data: [DONE]\n\n"));
    };

    Ok(Body::from_stream(body_stream))
}

/// Non-streaming equivalent of `proxy_stream_with_thinking_budget`.
///
/// Runs both calls internally with `stream:true` and assembles a single
/// OpenAI-compatible non-streaming response with separate `reasoning_content`
/// and `content` fields.
pub async fn proxy_nonstream_with_thinking_budget(
    client: &Client,
    engine_port: u16,
    path: &str,
    mut original_body: serde_json::Value,
    original_max_tokens: u32,
    thinking_budget: u32,
    inline_think: bool,
) -> Result<(u16, String), (u16, String)> {
    let url = format!("http://127.0.0.1:{}{}", engine_port, path);
    debug!(url = %url, thinking_budget, "Starting two-call thinking budget (non-stream)");

    let thinking_budget = if inline_think {
        fit_thinking_budget(client, engine_port, &original_body, thinking_budget).await
    } else {
        thinking_budget
    };

    // Both calls are streams, and streams have token counts only when asked.
    original_body["stream_options"] = serde_json::json!({ "include_usage": true });

    // Call 1: thinking phase
    let mut body1 = original_body.clone();
    if let Some(obj) = body1.as_object_mut() {
        obj.insert(
            "max_tokens".to_string(),
            serde_json::Value::from(thinking_budget),
        );
        obj.insert("stream".to_string(), serde_json::Value::Bool(true));
        obj.remove("thinking_budget");
        set_enable_thinking(obj, true);
    }

    let resp1 = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&body1).unwrap_or_default())
        .send()
        .await
        .map_err(|e| {
            (
                502u16,
                format!("{{\"error\":\"Engine unavailable: {}\"}}", e),
            )
        })?;

    if !resp1.status().is_success() {
        let status = resp1.status().as_u16();
        return Err((status, resp1.text().await.unwrap_or_default()));
    }

    let first = stream_call1_accumulate(
        resp1,
        thinking_budget,
        None,
        inline_think,
        Some(THINKING_TIME_LIMIT),
    )
    .await
    .map_err(|e| (500u16, e))?;

    // Natural finish — assemble from call-1 only
    if first.finish_reason.as_deref() != Some("length") {
        info!(
            finish = ?first.finish_reason,
            reasoning_len = first.reasoning.len(),
            content_len = first.content.len(),
            "Call-1 (non-stream) finished naturally; assembling from Call-1 only"
        );
        let finish = first.finish_reason.clone();
        let finish = finish.unwrap_or_else(|| "stop".to_string());
        return Ok((200, first.into_completion(finish)));
    }

    // Budget exhausted — Call 2 (Fix #2 empty-guard, three sub-cases mirroring
    // the streaming path).
    //
    //   b. reasoning empty, content present → return the content as the answer.
    if first.reasoning.is_empty() && !first.content.is_empty() {
        info!(
            content_len = first.content.len(),
            "Call-1 (non-stream) budget exhausted, no reasoning but content present; returning content"
        );
        return Ok((200, first.into_completion("length".to_string())));
    }

    //   a. reasoning present → Call-2 (reasoning prefill + answer).
    //   c. reasoning empty, content empty → plain-answer fallback.
    let is_fallback = first.reasoning.is_empty();
    let body2 = if is_fallback {
        warn!(
            "Call-1 produced neither reasoning nor content; issuing plain-answer fallback (Fix #2)"
        );
        build_plain_answer_body(&original_body, original_max_tokens)
    } else {
        let remaining = original_max_tokens
            .saturating_sub(thinking_budget)
            .max(MIN_ANSWER_TOKENS);
        info!(
            thinking_budget,
            reasoning_len = first.reasoning.len(),
            remaining_tokens = remaining,
            "Call-1 (non-stream) budget exhausted; executing Call-2"
        );
        build_call2_body(&original_body, &first.reasoning, remaining, inline_think)
    };

    let resp2 = send_call2(
        client,
        &url,
        serde_json::to_vec(&body2).unwrap_or_default(),
    )
    .await
    .map_err(|e| {
        warn!(error = %e, "Call-2 (non-stream) request failed after retry");
        let err = serde_json::json!({"error": {"message": format!("Call-2 failed: {e}"), "type": "server_error", "param": null, "code": null}});
        (502u16, err.to_string())
    })?;

    if !resp2.status().is_success() {
        let status = resp2.status().as_u16();
        return Err((status, resp2.text().await.unwrap_or_default()));
    }

    // Accumulate Call 2 content. Call-2 runs with enable_thinking:false so it
    // should emit plain answer content; inline_think is harmless (no tags to split).
    let second = stream_call1_accumulate(resp2, u32::MAX, None, inline_think, None)
        .await
        .map_err(|e| (500u16, e))?;

    // Fix #2: if the plain-answer fallback ALSO produced nothing, surface a
    // structured error rather than a 200 with a blank answer.
    if is_fallback && second.content.trim().is_empty() {
        warn!("Plain-answer fallback produced no content; returning structured error");
        return Err((
            502u16,
            r#"{"error":{"message":"Model produced no output (reasoning and answer both empty)","type":"server_error","param":null,"code":null}}"#.to_string(),
        ));
    }

    let pick = |first: String, second: String| if first.is_empty() { second } else { first };
    let answer = Collected {
        usage: usage_of_both(first.usage.as_ref(), second.usage.as_ref()),
        reasoning: first.reasoning,
        content: second.content,
        id: pick(first.id, second.id),
        model: pick(first.model, second.model),
        finish_reason: None,
    };
    let finish = second.finish_reason.unwrap_or_else(|| "stop".to_string());
    Ok((200, answer.into_completion(finish)))
}

// =============================================================================
// Stateful SSE rewriter — think-tag streaming support
// =============================================================================

/// Rewrite a single parsed SSE `data: {...}` JSON value in-place.
///
/// If the delta has a `content` field, run it through the rewriter and replace with:
/// - `delta.reasoning_content` = reasoning text (or `null` if empty)
/// - `delta.content`           = answer text (or `null` if empty)
fn rewrite_sse_chunk(chunk: &mut serde_json::Value, rewriter: &mut ThinkSplitter) {
    if let Some(choices) = chunk.get_mut("choices").and_then(|c| c.as_array_mut())
        && let Some(choice) = choices.first_mut()
        && let Some(delta) = choice.get_mut("delta").and_then(|d| d.as_object_mut())
    {
        // Only rewrite if there's a content field (skip role-only deltas)
        if let Some(content_val) = delta.remove("content") {
            let content_str = content_val.as_str().unwrap_or("");
            let (reasoning, content) = rewriter.push(content_str);

            delta.insert(
                "reasoning_content".to_string(),
                if reasoning.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::String(reasoning)
                },
            );
            delta.insert(
                "content".to_string(),
                if content.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::String(content)
                },
            );
        }
    }
}

/// Streaming proxy that rewrites `<think>`/`</think>` tags in `delta.content` into
/// proper `delta.reasoning_content` / `delta.content` fields.
///
/// Used for the oMLX streaming path when `think: true` is requested. After Phase 1,
/// oMLX no longer receives `enable_thinking` and instead emits Qwen3's natural
/// `<think>…</think>` reasoning inside `delta.content`. This function makes the
/// output API-compatible by rewriting it on the fly.
///
/// The rewriter handles `<think>` and `</think>` tags that span SSE chunk boundaries
/// using a stateful tag buffer. Non-thinking models (no `<think>` in output) are
/// unaffected — the rewriter passes content through unchanged.
pub async fn proxy_stream_rewriting_think_tags(
    client: &Client,
    engine_port: u16,
    path: &str,
    body: Bytes,
) -> Result<Body, (u16, String)> {
    let url = format!("http://127.0.0.1:{}{}", engine_port, path);
    debug!(url = %url, "Proxying streaming request with think-tag rewrite");

    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| {
            error!(error = %e, "Failed to proxy think-rewrite stream to engine");
            (
                502u16,
                format!("{{\"error\":\"Engine unavailable: {}\"}}", e),
            )
        })?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err((status, text));
    }

    let mut byte_stream = resp.bytes_stream();

    let output = stream! {
        // Safety guard against a runaway generation streaming forever. Sized to
        // the Call-1 accumulator's guards (16384 lines / ~1 MB of text): this
        // path also carries native-reasoning models (phi4:reasoning) whose
        // max_tokens floor is 4096 — the previous 4096-line cap could abort a
        // legitimate full-budget generation. The engine's own max_tokens bounds
        // generation; these are backstops only.
        const MAX_SSE_LINES: usize = 16384;
        const MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024; // 4 MB
        let mut sse_line_count: usize = 0;
        let mut total_bytes: usize = 0;

        let mut line_buf = String::new();
        let mut rewriter = ThinkSplitter::default();
        let mut aborted = false;

        'outer: while let Some(chunk_result) = byte_stream.next().await {
            let bytes = match chunk_result {
                Ok(b) => b,
                Err(e) => {
                    error!(error = %e, "Stream read error in think-tag rewriter");
                    break;
                }
            };
            total_bytes += bytes.len();
            line_buf.push_str(&String::from_utf8_lossy(&bytes));

            // Check byte limit first (fast path before line parsing)
            if total_bytes > MAX_TOTAL_BYTES {
                warn!(
                    total_bytes,
                    "Streaming think-tag rewriter safety limit reached (byte size) — aborting"
                );
                aborted = true;
                break;
            }

            // Process all complete lines
            while let Some(nl) = line_buf.find('\n') {
                let raw_line = line_buf[..nl].trim_end_matches('\r').to_string();
                line_buf.drain(..=nl);

                // Count only non-empty data lines against the limit
                if raw_line.starts_with("data: ") && raw_line != "data: [DONE]" {
                    sse_line_count += 1;
                    if sse_line_count > MAX_SSE_LINES {
                        warn!(
                            sse_line_count,
                            "Streaming think-tag rewriter safety limit reached (line count) — aborting"
                        );
                        aborted = true;
                        break 'outer;
                    }
                }

                let rewritten = rewrite_sse_line(&raw_line, &mut rewriter);
                yield Ok::<Bytes, std::io::Error>(Bytes::from(format!("{rewritten}\n")));
            }
        }

        if aborted {
            // Emit a terminal error SSE event so the client knows the stream was cut
            let err = serde_json::json!({
                "error": {
                    "message": "Generation exceeded streaming safety limits (possible infinite thinking loop)",
                    "type": "server_error"
                }
            });
            yield Ok(Bytes::from(format!("data: {}\n\ndata: [DONE]\n\n", serde_json::to_string(&err).unwrap_or_default())));
            return;
        }

        // Flush partial line buffer (rare edge: stream cut without trailing newline)
        if !line_buf.trim().is_empty() {
            let rewritten = rewrite_sse_line(line_buf.trim_end_matches('\r'), &mut rewriter);
            yield Ok(Bytes::from(format!("{rewritten}\n")));
        }

        // Flush any bytes buffered for partial tag detection
        let (leftover_reasoning, leftover_content) = rewriter.flush();
        if !leftover_reasoning.is_empty() || !leftover_content.is_empty() {
            let delta = serde_json::json!({
                "choices": [{
                    "delta": {
                        "reasoning_content": if leftover_reasoning.is_empty() { serde_json::Value::Null } else { serde_json::Value::String(leftover_reasoning) },
                        "content": if leftover_content.is_empty() { serde_json::Value::Null } else { serde_json::Value::String(leftover_content) }
                    }
                }]
            });
            yield Ok(Bytes::from(format!("data: {}\n\n", serde_json::to_string(&delta).unwrap_or_default())));
        }
    };

    Ok(Body::from_stream(output))
}

/// Streaming proxy for **native-reasoning oMLX models** that drops the trailing
/// `content` delta which merely echoes the full accumulated reasoning on
/// `finish=length` (Fix #1, ADR-007).
///
/// Native-reasoning models (`qwen3:4b:thinking`, `phi4:reasoning`) bypass the
/// budget orchestrator and stream straight through. On truncation oMLX emits the
/// reasoning as `reasoning_content` deltas and then re-emits the *entire*
/// reasoning once as a single `content` delta — a duplicate, not an answer. This
/// proxy accumulates reasoning and suppresses any `content` delta whose text
/// exactly equals the accumulated reasoning (length-guarded). All other deltas —
/// including legitimate answers on natural `stop` — pass through unchanged.
pub async fn proxy_stream_dedup_native_reasoning(
    client: &Client,
    engine_port: u16,
    path: &str,
    body: Bytes,
) -> Result<Body, (u16, String)> {
    let url = format!("http://127.0.0.1:{}{}", engine_port, path);
    debug!(url = %url, "Proxying streaming request with native-reasoning dedup");

    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| {
            error!(error = %e, "Failed to proxy dedup stream to engine");
            (
                502u16,
                format!("{{\"error\":\"Engine unavailable: {}\"}}", e),
            )
        })?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err((status, text));
    }

    let mut byte_stream = resp.bytes_stream();
    let output = stream! {
        let mut line_buf = String::new();
        let mut reasoning_buf = String::new();

        while let Some(chunk_result) = byte_stream.next().await {
            let bytes = match chunk_result {
                Ok(b) => b,
                Err(e) => { error!(error = %e, "Stream read error in dedup proxy"); break; }
            };
            line_buf.push_str(&String::from_utf8_lossy(&bytes));

            while let Some(nl) = line_buf.find('\n') {
                let raw_line = line_buf[..nl].trim_end_matches('\r').to_string();
                line_buf.drain(..=nl);

                let data = match raw_line.strip_prefix("data: ") {
                    Some(d) => d.trim(),
                    None => { yield Ok::<Bytes, std::io::Error>(Bytes::from(format!("{raw_line}\n"))); continue; }
                };
                if data == "[DONE]" {
                    yield Ok(Bytes::from("data: [DONE]\n\n"));
                    continue;
                }
                let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
                    yield Ok(Bytes::from(format!("{raw_line}\n")));
                    continue;
                };

                // Accumulate reasoning; detect the duplicate content echo.
                if let Some(r) = val.pointer("/choices/0/delta/reasoning_content").and_then(|v| v.as_str()) {
                    reasoning_buf.push_str(r);
                }
                let is_dup = val
                    .pointer("/choices/0/delta/content")
                    .and_then(|v| v.as_str())
                    .is_some_and(|c| is_reasoning_echo(c, &reasoning_buf));
                if is_dup {
                    debug!("Fix #1: suppressing streamed content delta duplicating reasoning");
                    continue; // drop the duplicate echo
                }

                yield Ok(Bytes::from(format!("{raw_line}\n")));
            }
        }

        if !line_buf.trim().is_empty() {
            yield Ok(Bytes::from(format!("{}\n", line_buf.trim_end_matches('\r'))));
        }
    };

    Ok(Body::from_stream(output))
}

/// Rewrite a single raw SSE line (e.g. `data: {...}`) through the tag rewriter.
/// Non-data lines (empty lines, `event:`, `[DONE]`) are returned unchanged.
fn rewrite_sse_line(line: &str, rewriter: &mut ThinkSplitter) -> String {
    let data = match line.strip_prefix("data: ") {
        Some(d) => d.trim(),
        None => return line.to_string(), // pass through: empty / event: / comment lines
    };

    // Pass [DONE] through unchanged
    if data == "[DONE]" {
        return line.to_string();
    }

    // Attempt to parse and rewrite the JSON chunk
    let Ok(mut chunk_val) = serde_json::from_str::<serde_json::Value>(data) else {
        return line.to_string(); // Unparseable — pass through
    };

    rewrite_sse_chunk(&mut chunk_val, rewriter);

    format!(
        "data: {}",
        serde_json::to_string(&chunk_val).unwrap_or_else(|_| data.to_string())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Batch 2 §2.3: normalise_chat_response tok/s stamping ────────────────

    #[test]
    fn test_normalise_chat_response_adds_tokens_per_second() {
        let raw = serde_json::json!({
            "object": "chat.completion",
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30}
        })
        .to_string();
        let out = normalise_chat_response(raw, std::time::Duration::from_millis(500));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        // 20 completion_tokens / 0.5s = 40 tok/s
        assert_eq!(v["usage"]["tokens_per_second"], 40.0);
        // Original fields must survive untouched.
        assert_eq!(v["usage"]["completion_tokens"], 20);
    }

    #[test]
    fn test_normalise_chat_response_omits_tokens_per_second_when_no_completion_tokens() {
        let raw = serde_json::json!({
            "object": "chat.completion",
            "choices": [{"message": {"role": "assistant", "content": ""}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 0, "total_tokens": 10}
        })
        .to_string();
        let out = normalise_chat_response(raw, std::time::Duration::from_millis(500));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["usage"].get("tokens_per_second").is_none());
    }

    #[test]
    fn test_normalise_chat_response_non_chat_completion_unaffected() {
        // Early-return path (embeddings-shaped, no `object: chat.completion`)
        // must still pass through unchanged — the tok/s logic never runs.
        let raw = serde_json::json!({"object": "list", "data": []}).to_string();
        let out = normalise_chat_response(raw.clone(), std::time::Duration::from_secs(1));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["object"], "list");
        assert!(v.get("usage").is_none());
    }

    // ── Fix #1: native-reasoning echo dedup ──────────────────────────────────

    #[test]
    fn test_is_reasoning_echo_exact_long_match() {
        let reasoning = "Let me work through this carefully step by step to reach the answer.";
        assert!(is_reasoning_echo(reasoning, reasoning));
        // trimmed comparison
        assert!(is_reasoning_echo(&format!("  {reasoning}  "), reasoning));
    }

    #[test]
    fn test_is_reasoning_echo_rejects_short_reasoning() {
        // Below the min-length guard — never treated as an echo (false-positive guard).
        let short = "2+2=4";
        assert!(!is_reasoning_echo(short, short));
    }

    #[test]
    fn test_is_reasoning_echo_rejects_real_answer() {
        let reasoning = "Let me work through this carefully step by step to reach the answer.";
        // A genuine, different answer must survive.
        assert!(!is_reasoning_echo("The answer is 42.", reasoning));
        // A partial overlap (not a full verbatim copy) must survive.
        assert!(!is_reasoning_echo("Let me work through this", reasoning));
    }

    #[test]
    fn test_is_reasoning_echo_empty_reasoning() {
        assert!(!is_reasoning_echo("anything", ""));
        assert!(!is_reasoning_echo("", ""));
    }

    // ── terminal_finish_chunk (§1.1: always a terminal chunk before [DONE]) ──

    #[test]
    fn test_terminal_finish_chunk_has_nonnull_finish_reason() {
        let bytes = terminal_finish_chunk("cmpl-1", "my-model", "length");
        let s = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(s.starts_with("data: "));
        assert!(s.ends_with("\n\n"));

        let json_str = s.trim_start_matches("data: ").trim_end();
        let val: serde_json::Value = serde_json::from_str(json_str).unwrap();
        assert_eq!(val["id"], "cmpl-1");
        assert_eq!(val["model"], "my-model");
        assert_eq!(val["object"], "chat.completion.chunk");
        assert_eq!(val["choices"][0]["delta"], serde_json::json!({}));
        assert!(
            !val["choices"][0]["finish_reason"].is_null(),
            "finish_reason must never be null on the terminal chunk"
        );
        assert_eq!(val["choices"][0]["finish_reason"], "length");
    }

    #[test]
    fn test_terminal_finish_chunk_stop_variant() {
        let bytes = terminal_finish_chunk("id-2", "model-2", "stop");
        let s = String::from_utf8(bytes.to_vec()).unwrap();
        let json_str = s.trim_start_matches("data: ").trim_end();
        let val: serde_json::Value = serde_json::from_str(json_str).unwrap();
        assert_eq!(val["choices"][0]["finish_reason"], "stop");
    }

    // ── Call-1 finish routing (mid-stream abort → no silent blank) ───────────

    #[test]
    fn test_call1_finished_clean_stop_is_answer() {
        // Clean finish → Call-1 content is the answer, regardless of content.
        assert!(call1_finished_with_answer(Some("stop"), true));
        assert!(call1_finished_with_answer(Some("stop"), false));
        assert!(call1_finished_with_answer(Some("eos"), false));
    }

    #[test]
    fn test_call1_length_is_not_final_answer() {
        // Budget exhausted → must run Call-2 / guards even if some content leaked.
        assert!(!call1_finished_with_answer(Some("length"), true));
        assert!(!call1_finished_with_answer(Some("length"), false));
    }

    #[test]
    fn test_call1_missing_marker_routes_on_content() {
        // Engine omitted finish_reason: complete iff content was produced.
        assert!(call1_finished_with_answer(None, true));
        // No marker AND no content = abnormal abort → drop to empty-guard (recover
        // an answer) instead of emitting a silent blank.
        assert!(!call1_finished_with_answer(None, false));
    }

    // ── ThinkSplitter SSE rewriter tests ─────────────────────────────────────

    #[test]
    fn test_rewriter_passthrough_no_tags() {
        let mut r = ThinkSplitter::default();
        let (reasoning, content) = r.push("Hello world");
        assert_eq!(reasoning, "");
        assert_eq!(content, "Hello world");
    }

    #[test]
    fn test_rewriter_full_think_block_in_one_chunk() {
        let mut r = ThinkSplitter::default();
        let (reasoning, content) = r.push("<think>I reason</think>Answer");
        assert_eq!(reasoning, "I reason");
        assert_eq!(content, "Answer");
    }

    #[test]
    fn test_rewriter_think_open_tag_split_across_chunks() {
        let mut r = ThinkSplitter::default();
        // Chunk 1 ends mid-tag
        let (r1, c1) = r.push("<thi");
        assert_eq!(r1, "");
        assert_eq!(c1, ""); // buffered, not emitted yet

        // Chunk 2 completes the tag + reasoning
        let (r2, c2) = r.push("nk>reasoning");
        assert_eq!(r2, "reasoning");
        assert_eq!(c2, "");
    }

    #[test]
    fn test_rewriter_think_close_tag_split_across_chunks() {
        let mut r = ThinkSplitter::default();
        // Enter thinking mode
        r.push("<think>");
        // Chunk ends mid-close-tag
        let (r1, c1) = r.push("some reasoning</th");
        assert_eq!(r1, "some reasoning");
        assert_eq!(c1, "");

        // Chunk 2 completes close tag + answer
        let (r2, c2) = r.push("ink>The answer");
        assert_eq!(r2, "");
        assert_eq!(c2, "The answer");
    }

    #[test]
    fn test_rewriter_content_before_think_block() {
        let mut r = ThinkSplitter::default();
        let (reasoning, content) = r.push("Prefix<think>reasons</think>Suffix");
        assert_eq!(reasoning, "reasons");
        assert_eq!(content, "PrefixSuffix");
    }

    #[test]
    fn test_rewriter_no_think_tag_non_thinking_model() {
        let mut r = ThinkSplitter::default();
        // Non-thinking model: all goes to content
        let (r1, c1) = r.push("Chunk one ");
        let (r2, c2) = r.push("chunk two");
        assert_eq!(r1, "");
        assert_eq!(c1, "Chunk one ");
        assert_eq!(r2, "");
        assert_eq!(c2, "chunk two");
    }

    #[test]
    fn test_rewrite_sse_line_done_passthrough() {
        let mut r = ThinkSplitter::default();
        let result = rewrite_sse_line("data: [DONE]", &mut r);
        assert_eq!(result, "data: [DONE]");
    }

    #[test]
    fn test_rewrite_sse_line_empty_passthrough() {
        let mut r = ThinkSplitter::default();
        let result = rewrite_sse_line("", &mut r);
        assert_eq!(result, "");
    }

    #[test]
    fn test_rewrite_sse_line_rewrites_content_to_reasoning() {
        let mut r = ThinkSplitter::default();
        // Put splitter into thinking mode first
        r.push("<think>");

        let line = r#"data: {"choices":[{"delta":{"content":"I think therefore"}}]}"#;
        let result = rewrite_sse_line(line, &mut r);

        let parsed: serde_json::Value =
            serde_json::from_str(result.strip_prefix("data: ").unwrap()).unwrap();
        assert!(parsed["choices"][0]["delta"]["content"].is_null());
        assert_eq!(
            parsed["choices"][0]["delta"]["reasoning_content"],
            "I think therefore"
        );
    }

    #[test]
    fn test_rewrite_sse_line_rewrites_content_to_content() {
        let mut r = ThinkSplitter::default();
        // In answer mode (default)
        let line = r#"data: {"choices":[{"delta":{"content":"The answer is 4"}}]}"#;
        let result = rewrite_sse_line(line, &mut r);

        let parsed: serde_json::Value =
            serde_json::from_str(result.strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(parsed["choices"][0]["delta"]["content"], "The answer is 4");
        assert!(parsed["choices"][0]["delta"]["reasoning_content"].is_null());
    }

    // ── stream_call1_accumulate: time limit ──────────────────────────────────
    /// Serves `head`, then repeats `tail` for as long as the client reads.
    async fn spawn_sse(head: &'static str, tail: &'static str) -> reqwest::Response {
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move || async move {
                let first = futures::stream::iter([head]);
                let rest = futures::stream::repeat(tail).take(if tail.is_empty() {
                    0
                } else {
                    usize::MAX
                });
                Body::from_stream(first.chain(rest).map(Ok::<_, std::io::Error>))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        build_proxy_client().get(url).send().await.unwrap()
    }

    #[tokio::test]
    async fn thinking_that_runs_out_of_time_ends_like_an_exhausted_budget() {
        let thought = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hm \"}}]}\n\n";
        let resp = spawn_sse(thought, thought).await;
        let limit = Some(std::time::Duration::from_millis(20));
        let call = stream_call1_accumulate(resp, 2048, None, true, limit)
            .await
            .unwrap();
        assert!(call.reasoning.starts_with("hm "));
        assert_eq!(call.content, "");
        assert_eq!(call.finish_reason.as_deref(), Some("length"));
    }

    #[tokio::test]
    async fn an_answer_that_has_begun_is_not_cut_off_by_the_thinking_time_limit() {
        let resp = spawn_sse(
            concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hm\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"five \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"cents\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            ),
            "",
        )
        .await;
        let limit = Some(std::time::Duration::ZERO);
        let call = stream_call1_accumulate(resp, 2048, None, true, limit)
            .await
            .unwrap();
        assert_eq!(call.content, "five cents");
        assert_eq!(call.finish_reason.as_deref(), Some("stop"));
    }

    // ── usage_of_both ────────────────────────────────────────────────────────
    #[test]
    fn two_calls_count_the_clients_prompt_once_and_everything_generated() {
        let first = serde_json::json!({ "prompt_tokens": 42, "completion_tokens": 100 });
        let second = serde_json::json!({ "prompt_tokens": 148, "completion_tokens": 7 });
        let both = usage_of_both(Some(&first), Some(&second)).unwrap();
        assert_eq!(
            both,
            serde_json::json!({ "prompt_tokens": 42, "completion_tokens": 107, "total_tokens": 149 })
        );
    }

    #[test]
    fn half_a_sum_is_not_reported() {
        let counts = serde_json::json!({ "prompt_tokens": 42, "completion_tokens": 100 });
        assert_eq!(usage_of_both(None, Some(&counts)), None);
        assert_eq!(usage_of_both(Some(&counts), None), None);
    }

    // ── thinking_budget_for_context ──────────────────────────────────────────
    #[test]
    fn thinking_budget_leaves_room_for_an_answer_in_a_small_context() {
        // The CPU case that failed TC-E13: context 2048, default budget 2048.
        let budget = thinking_budget_for_context(2048, 2048, 42);
        assert_eq!(budget, 2048 - 42 - 32 - 64);
    }

    #[test]
    fn thinking_budget_is_unchanged_when_the_context_holds_it() {
        assert_eq!(thinking_budget_for_context(2048, 32768, 42), 2048);
        assert_eq!(thinking_budget_for_context(256, 2048, 42), 256);
    }

    #[test]
    fn thinking_budget_stays_positive_when_the_prompt_fills_the_context() {
        assert_eq!(thinking_budget_for_context(2048, 2048, 2040), 1);
        assert_eq!(thinking_budget_for_context(2048, 2048, 5000), 1);
    }

    // ── build_call2_body unit tests ───────────────────────────────────────────

    #[test]
    fn test_build_call2_body_inline_appends_closed_think_block() {
        // inline_think=true (llama.cpp / SGLang): reasoning prefilled as an
        // ASSISTANT turn that the engine continues into the answer.
        let body = serde_json::json!({
            "model": "qwen3.5-4b-4bit",
            "messages": [{"role": "user", "content": "What is 2+2?"}],
            "max_tokens": 2048,
            "stream": true
        });
        let result = build_call2_body(&body, "I reasoned hard", 512, true);

        let messages = result["messages"].as_array().unwrap();
        // Original message + appended assistant turn
        assert_eq!(messages.len(), 2);
        let assistant = &messages[1];
        assert_eq!(assistant["role"], "assistant");
        let content = assistant["content"].as_str().unwrap();
        assert!(
            content.contains("<think>I reasoned hard</think>"),
            "must wrap reasoning in closed think tags"
        );
    }

    #[test]
    fn test_build_call2_body_inline_sets_continuation_contract() {
        // b9141+ prefill API: continue_final_message must pair with
        // add_generation_prompt:false; echo:false (b9861+) keeps the engine
        // from rebuilding the <think> prefill into the response (the
        // playground think-leak, 2026-07-06). Older builds ignore unknowns.
        let body = serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "q"}],
            "max_tokens": 2048
        });
        let result = build_call2_body(&body, "r", 512, true);
        assert_eq!(result["continue_final_message"], true);
        assert_eq!(result["add_generation_prompt"], false);
        assert_eq!(result["echo"], false);

        // oMLX path (user-turn feedback) must NOT get continuation flags —
        // there is no assistant prefill to continue.
        let result = build_call2_body(&body, "r", 512, false);
        assert!(result.get("continue_final_message").is_none());
        assert!(result.get("add_generation_prompt").is_none());
        assert!(result.get("echo").is_none());
    }

    #[test]
    fn test_build_call2_body_omlx_uses_user_directive() {
        // inline_think=false (oMLX): reasoning fed back as a USER directive,
        // NOT an assistant prefill (oMLX regenerates assistant prefills and
        // echoes the reasoning as the answer — the duplication bug).
        let body = serde_json::json!({
            "model": "qwen3.5-4b-4bit",
            "messages": [{"role": "user", "content": "What is 2+2?"}],
            "max_tokens": 2048,
            "stream": true
        });
        let result = build_call2_body(&body, "I reasoned hard", 512, false);

        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        let turn = &messages[1];
        assert_eq!(
            turn["role"], "user",
            "oMLX Call 2 must feed reasoning back as a user turn, not assistant"
        );
        let content = turn["content"].as_str().unwrap();
        assert!(
            content.contains("I reasoned hard"),
            "must include the prior reasoning for context"
        );
        assert!(
            content.to_lowercase().contains("final answer"),
            "must instruct the model to give only the final answer"
        );
        assert!(
            !content.contains("<think>"),
            "oMLX directive must not wrap reasoning in <think> tags"
        );
    }

    #[test]
    fn test_build_call2_body_sets_enable_thinking_false() {
        let body = serde_json::json!({
            "model": "qwen3.5-4b-4bit",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 2048
        });
        // enable_thinking:false must hold regardless of engine.
        for inline in [true, false] {
            let result = build_call2_body(&body, "some reasoning", 512, inline);
            assert_eq!(
                result["chat_template_kwargs"]["enable_thinking"], false,
                "Call 2 must suppress thinking mode (inline_think={inline})"
            );
        }
    }

    #[test]
    fn test_build_call2_body_sets_remaining_max_tokens() {
        let body = serde_json::json!({
            "model": "qwen3.5-4b-4bit",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 4096
        });
        let result = build_call2_body(&body, "reasoning", 768, true);
        assert_eq!(
            result["max_tokens"], 768,
            "max_tokens must be overridden to remaining budget"
        );
    }

    // ── build_plain_answer_body unit tests (Fix #2 fallback) ──────────────────

    #[test]
    fn test_build_plain_answer_body_disables_thinking_keeps_messages() {
        let body = serde_json::json!({
            "model": "qwen3.5-4b-4bit",
            "messages": [{"role": "user", "content": "What is 2+2?"}],
            "max_tokens": 256,
            "thinking_budget": 2048,
            "stream": false
        });
        let result = build_plain_answer_body(&body, 2048);

        // Original messages are preserved verbatim — no synthetic reasoning turn.
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "What is 2+2?");

        // Thinking suppressed, full budget restored, internal stream forced, private field stripped.
        assert_eq!(result["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(result["max_tokens"], 2048);
        assert_eq!(result["stream"], true);
        assert!(result.get("thinking_budget").is_none());
    }

    #[test]
    fn test_build_call2_body_strips_thinking_budget() {
        let body = serde_json::json!({
            "model": "qwen3.5-4b-4bit",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 2048,
            "thinking_budget": 4096
        });
        let result = build_call2_body(&body, "reasoning", 512, false);
        assert!(
            result.get("thinking_budget").is_none(),
            "thinking_budget must be stripped from Call 2 body"
        );
    }

    #[test]
    fn test_build_call2_body_always_streams() {
        let body = serde_json::json!({
            "model": "qwen3.5-4b-4bit",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 2048,
            "stream": false   // original was non-streaming
        });
        let result = build_call2_body(&body, "reasoning", 512, true);
        assert_eq!(
            result["stream"], true,
            "Call 2 must always be stream:true internally"
        );
    }

    // ── set_enable_thinking unit tests ────────────────────────────────────────

    #[test]
    fn test_set_enable_thinking_creates_kwargs() {
        let mut body = serde_json::json!({"model": "m", "messages": []});
        let obj = body.as_object_mut().unwrap();
        set_enable_thinking(obj, true);
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
    }

    #[test]
    fn test_set_enable_thinking_overwrites_existing() {
        let mut body = serde_json::json!({
            "model": "m",
            "chat_template_kwargs": {"enable_thinking": false, "other": "keep"}
        });
        let obj = body.as_object_mut().unwrap();
        set_enable_thinking(obj, true);
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(
            body["chat_template_kwargs"]["other"], "keep",
            "sibling kwargs must be preserved"
        );
    }

    /// Call-1 must request enable_thinking:true so oMLX emits delta.reasoning_content
    /// (quants like 2b:4bit produce no reasoning otherwise). This mirrors the body1
    /// patch inside the budget orchestrators.
    #[test]
    fn test_call1_body_patch_sets_enable_thinking_true() {
        let original = serde_json::json!({
            "model": "qwen3.5-2b-4bit",
            "messages": [{"role": "user", "content": "hi"}],
            "thinking_budget": 2048
        });
        let mut body1 = original.clone();
        let obj = body1.as_object_mut().unwrap();
        obj.insert("max_tokens".to_string(), serde_json::Value::from(2048u32));
        obj.insert("stream".to_string(), serde_json::Value::Bool(true));
        obj.remove("thinking_budget");
        set_enable_thinking(obj, true);

        assert_eq!(body1["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(body1["max_tokens"], 2048);
        assert!(body1.get("thinking_budget").is_none());
    }

    // ── CHARACTERIZATION: full inline-<think> stream replay ───────────────────
    // Locks the llama.cpp/sglang template path end-to-end: a realistic stream
    // where the <think>/</think> tags and surrounding text are split awkwardly
    // across deltas (mid-tag boundaries) must still reassemble into exactly the
    // intended reasoning vs answer. The refactor consolidates this rewriter into
    // thinking/splitter.rs — this test is the behavioural oracle for that move.
    #[test]
    fn test_characterize_inline_think_chunked_stream_reassembly() {
        // Intended logical output: reasoning="Let me think step by step. 2+2=4."
        //                          answer  ="The answer is 4."
        // Delivered as awkward chunks (tags + words straddle delta boundaries):
        let deltas = [
            "<thi",             // partial open tag
            "nk>Let me think ", // completes open tag + reasoning
            "step by step. ",
            "2+2=4.",
            "</thin",        // partial close tag
            "k>The answer ", // completes close tag + answer begins
            "is 4.",
        ];

        let mut r = ThinkSplitter::default();
        let mut reasoning = String::new();
        let mut content = String::new();
        for d in deltas {
            let (re, co) = r.push(d);
            reasoning.push_str(&re);
            content.push_str(&co);
        }
        let (re, co) = r.flush();
        reasoning.push_str(&re);
        content.push_str(&co);

        assert_eq!(reasoning, "Let me think step by step. 2+2=4.");
        assert_eq!(content, "The answer is 4.");
    }

    // Reasoning-only stream that is truncated mid-thought (budget exhausted,
    // finish=length): everything stays reasoning, answer is empty, and flush
    // must not leak a dangling partial close tag into content.
    #[test]
    fn test_characterize_inline_think_truncated_midreasoning() {
        let deltas = ["<think>still reasoning when cut off</thin"];
        let mut r = ThinkSplitter::default();
        let mut reasoning = String::new();
        let mut content = String::new();
        for d in deltas {
            let (re, co) = r.push(d);
            reasoning.push_str(&re);
            content.push_str(&co);
        }
        let (re, co) = r.flush();
        reasoning.push_str(&re);
        content.push_str(&co);

        // The dangling "</thin" was buffered as a possible tag; on flush it is
        // emitted in the current (thinking) mode → reasoning, never content.
        assert_eq!(reasoning, "still reasoning when cut off</thin");
        assert_eq!(
            content, "",
            "truncated reasoning must not leak into the answer"
        );
    }
}
