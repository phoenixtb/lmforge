pub mod adapter;
pub mod splitter;

pub use adapter::{ThinkingAdapter, adapter_for_engine};
pub use splitter::ThinkSplitter;

use tracing::{debug, info, warn};

use crate::model::index::ModelCapabilities;

/// All thinking-related parameters extracted from (and stripped out of) a chat
/// completions request body in a single pass. Produced by [`prepare_request`].
///
/// Callers read from this struct for routing decisions; all thinking-specific
/// mutations have already been applied to `body` by the time it is returned.
#[derive(Debug)]
pub struct ThinkingContext {
    /// Client requested thinking (`think:true` or `chat_template_kwargs.enable_thinking:true`).
    pub has_think: bool,
    /// Reasoning-phase token cap, if specified (or defaulted). `None` when there
    /// is no think intent or when the budget orchestrator is not applicable.
    pub thinking_budget: Option<u32>,
    /// Client requested live `delta.reasoning_content` SSE events.
    pub stream_reasoning_deltas: bool,
    /// `max_tokens` from the original request body (before any mutation).
    /// Needed by the orchestrator to compute remaining tokens for Call-2.
    pub original_max_tokens: u32,
    /// True when the two-call budget orchestrator is applicable for this request.
    /// Requires: `has_think`, engine supports orchestrator, thinking model, not native-reasoning.
    pub can_use_budget: bool,
    /// True when the engine embeds reasoning as inline `<think>` tags inside `content`
    /// (llama.cpp / SGLang). False when the engine uses a dedicated `reasoning_content`
    /// field (oMLX).
    pub inline_think: bool,
    /// True when the model is a native-reasoning model (e.g. `phi4:reasoning`,
    /// DeepSeek-R1 distills). These emit reasoning in a single call and stay off the
    /// orchestrator; toggleable `:thinking` shortcuts (e.g. `qwen3:4b:thinking`) are NOT native.
    pub is_native_reasoning: bool,
}

/// Prepare a chat-completions body for thinking orchestration.
///
/// This single call replaces the multi-step preamble previously scattered
/// across the `chat_completions` handler in `openai.rs`:
///
/// 1. Extracts `has_think`, `thinking_budget`, `stream_reasoning_deltas`, and
///    `original_max_tokens` from `body` **before** any mutation.
/// 2. Applies anti-loop sampling defaults ([`apply_thinking_sampling_defaults`]).
/// 3. Applies engine-specific transformations ([`apply_think_for_engine`]).
/// 4. Strips LMForge-private fields (`thinking_budget`, `stream_reasoning_deltas`)
///    that engines don't understand.
/// 5. Resolves engine + model capabilities into `can_use_budget` and `inline_think`.
/// 6. Defaults `thinking_budget` to [`DEFAULT_THINKING_BUDGET`] when it was
///    omitted but the budget orchestrator is applicable.
///
/// After this call `body` is safe to forward to the engine.
pub fn prepare_request(
    body: &mut serde_json::Value,
    engine_id: &str,
    model_caps: Option<&ModelCapabilities>,
) -> ThinkingContext {
    // 1. Extract intent fields before any mutation (apply_think_for_engine removes them).
    enable_thinking_as_think(body);
    let has_think = request_has_think(body);

    let original_max_tokens: u32 = body
        .get("max_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(2048)
        .min(u32::MAX as u64) as u32;

    let thinking_budget_raw = extract_thinking_budget(body);
    let stream_reasoning_deltas = extract_stream_reasoning_deltas(body);

    // 2. Anti-loop sampling defaults (must run before apply_think_for_engine so
    //    oMLX penalty translation can see them).
    apply_thinking_sampling_defaults(body, has_think);

    // 3. Engine-specific transformations.
    apply_think_for_engine(body, engine_id, model_caps);

    // 4. Strip LMForge-private fields (engines have no concept of them).
    if let Some(obj) = body.as_object_mut() {
        obj.remove("thinking_budget");
        obj.remove("stream_reasoning_deltas");
        if let Some(extra) = obj.get_mut("extra_body").and_then(|v| v.as_object_mut()) {
            extra.remove("stream_reasoning_deltas");
        }
    }

    // 5. Resolve adapter + model flags into routing booleans.
    let thinking_adapter = adapter_for_engine(engine_id);
    let supports_orchestrator = thinking_adapter.supports_orchestrator();
    let inline_think = thinking_adapter.inline_think();

    let is_thinking_model = model_caps.map(|c| c.thinking).unwrap_or(false);
    let is_native_reasoning = model_caps.map(|c| c.native_reasoning).unwrap_or(false);

    // 5b. Native-reasoning budget floor. These models ignore `enable_thinking`
    //     and cannot be bounded by the two-call orchestrator, so a small
    //     `max_tokens` lets reasoning consume the whole budget and the answer
    //     never gets emitted (finish=length, empty content). Guarantee headroom
    //     instead — the industry-standard remedy. Floor only (never lowers a
    //     larger client value). Applies regardless of think on/off, since these
    //     models reason in both modes.
    let effective_max_tokens =
        apply_native_reasoning_budget_floor(body, is_native_reasoning, original_max_tokens);

    let can_use_budget =
        has_think && supports_orchestrator && is_thinking_model && !is_native_reasoning;

    // 6. Default thinking_budget when the orchestrator applies but the client omitted it.
    let thinking_budget = if can_use_budget && thinking_budget_raw.is_none() {
        Some(DEFAULT_THINKING_BUDGET)
    } else {
        thinking_budget_raw
    };

    ThinkingContext {
        has_think,
        thinking_budget,
        stream_reasoning_deltas,
        original_max_tokens: effective_max_tokens,
        can_use_budget,
        inline_think,
        is_native_reasoning,
    }
}

/// Minimum `max_tokens` floor applied to native-reasoning models.
///
/// Native-reasoning models (e.g. `phi4:reasoning`, `qwen3:Nb:thinking`) ignore
/// the `enable_thinking` chat-template flag, so the two-call budget orchestrator
/// cannot bound their reasoning. With a small `max_tokens` they spend the entire
/// budget thinking and emit no answer (`finish=length`, empty `content`) — the
/// blank-reply symptom.
///
/// The only robust remedy — and the one the entire industry uses — is to
/// guarantee headroom for the answer rather than recover after the fact:
///   • OpenAI: reserve ≥25k tokens for o-series reasoning + output.
///   • Anthropic: enforce `max_tokens > budget_tokens` (validation error).
///   • vLLM/llama.cpp/Qwen docs: publish per-task `max_tokens` minimums.
/// No provider issues a second call to recover a truncated answer.
///
/// 4096 covers observed reasoning (~700–1200 tok) plus a full answer with margin.
pub const NATIVE_REASONING_MIN_TOKENS: u32 = 4096;

/// Apply the native-reasoning `max_tokens` floor to an already-translated body
/// for callers that don't run the full [`prepare_request`] orchestration (e.g.
/// the Ollama `/api/chat` path). Reads `max_tokens` from `body` (default 2048).
pub fn apply_native_reasoning_floor(
    body: &mut serde_json::Value,
    model_caps: Option<&ModelCapabilities>,
) {
    let is_native_reasoning = model_caps.map(|c| c.native_reasoning).unwrap_or(false);
    let current = body
        .get("max_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(2048)
        .min(u32::MAX as u64) as u32;
    apply_native_reasoning_budget_floor(body, is_native_reasoning, current);
}

/// Raise `max_tokens` to [`NATIVE_REASONING_MIN_TOKENS`] for native-reasoning
/// models so reasoning cannot starve the answer. Floor only — a larger client
/// value is never lowered. Returns the effective `max_tokens` after the floor.
fn apply_native_reasoning_budget_floor(
    body: &mut serde_json::Value,
    is_native_reasoning: bool,
    current_max_tokens: u32,
) -> u32 {
    if !is_native_reasoning || current_max_tokens >= NATIVE_REASONING_MIN_TOKENS {
        return current_max_tokens;
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert(
            "max_tokens".to_string(),
            serde_json::Value::from(NATIVE_REASONING_MIN_TOKENS),
        );
    }
    // QUALITY-PLAN-2026-09 §1.7: this is by-design behaviour, not an error —
    // it fires on every think-on request with a small client `max_tokens`
    // (24 hits in one bench run at WARN). Demoted to INFO so it doesn't read
    // as noise/incident signal in logs.
    info!(
        client_max_tokens = current_max_tokens,
        floored_max_tokens = NATIVE_REASONING_MIN_TOKENS,
        "native-reasoning model: raised max_tokens to floor to avoid truncated-to-blank reply"
    );
    NATIVE_REASONING_MIN_TOKENS
}

/// Split inline `<think>…</think>` blocks out of `message.content` in an
/// assembled (non-streaming) chat-completions response, moving the reasoning
/// into `message.reasoning_content`. Used for native-reasoning models on
/// inline-think engines (llama.cpp / SGLang) whose templates hardwire
/// reasoning: llama-server doesn't recognise every such template, so raw tags
/// would otherwise leak into `content`. Returns `None` when nothing changed
/// (no tags present, or unparseable body) so callers can forward the original
/// text untouched.
pub fn split_think_in_response(text: &str) -> Option<String> {
    if !text.contains("<think>") {
        return None;
    }
    let mut val: serde_json::Value = serde_json::from_str(text).ok()?;
    let choices = val.get_mut("choices")?.as_array_mut()?;
    let mut changed = false;
    for choice in choices.iter_mut() {
        let Some(msg) = choice.get_mut("message").and_then(|m| m.as_object_mut()) else {
            continue;
        };
        let Some(content) = msg.get("content").and_then(|c| c.as_str()) else {
            continue;
        };
        if !content.contains("<think>") {
            continue;
        }
        let mut splitter = ThinkSplitter::default();
        let (mut reasoning, mut answer) = splitter.push(content);
        let (r2, a2) = splitter.flush();
        reasoning.push_str(&r2);
        answer.push_str(&a2);
        if reasoning.is_empty() {
            continue;
        }
        let existing = msg
            .get("reasoning_content")
            .and_then(|r| r.as_str())
            .unwrap_or("");
        let merged = if existing.is_empty() {
            reasoning
        } else {
            format!("{existing}{reasoning}")
        };
        msg.insert(
            "reasoning_content".to_string(),
            serde_json::Value::String(merged),
        );
        msg.insert("content".to_string(), serde_json::Value::String(answer));
        changed = true;
    }
    if changed {
        serde_json::to_string(&val).ok()
    } else {
        None
    }
}

/// Default reasoning-phase token cap applied when a client requests thinking
/// (`think:true`) on an oMLX thinking model but omits `thinking_budget`.
///
/// The two-call orchestrator is the only path that reliably separates
/// `reasoning_content` on oMLX, and call-1 must be bounded (it sends
/// `enable_thinking:true`, which is only safe under a hard token cap). Without
/// a budget the request would fall back to the `<think>`-tag rewriter, which
/// produces no reasoning on quants that don't emit native `<think>` tags
/// (e.g. `qwen3.5:2b:4bit`). Defaulting here gives every client a working,
/// bounded thinking flow. Matches docintel's configured default.
pub const DEFAULT_THINKING_BUDGET: u32 = 2048;

/// Conservative anti-loop sampling defaults for thinking mode.
///
/// Reasoning models (Qwen3-class especially) degenerate into repetition loops
/// — "Wait. Wait. …" — at low temperature with no penalty, burning the whole
/// reasoning budget and producing no answer. These mirror docintel's
/// `LLM_THINKING_*` defaults and the Playground's THINK_PROFILE.
const THINK_DEFAULT_TEMPERATURE: f64 = 0.6;
const THINK_DEFAULT_TOP_P: f64 = 0.95;
const THINK_DEFAULT_TOP_K: i64 = 20;
const THINK_DEFAULT_PRESENCE_PENALTY: f64 = 0.3;

/// Fill anti-loop sampling **defaults** for thinking requests — only when the
/// client OMITTED the field. This never overrides a client-supplied value
/// (LMForge's "client owns sampling" rule still holds); it only stops the
/// common case of a thinking request arriving with no sampling at all from
/// degenerating into a budget-burning loop with a blank answer.
///
/// Engine-agnostic: sets the OpenAI-standard fields. For oMLX,
/// `presence_penalty` is later translated to `repetition_penalty` by
/// `apply_think_for_engine`; for llama.cpp/SGLang it is supported natively.
/// MUST be called BEFORE `apply_think_for_engine` so that translation sees it.
///
/// No-op when `has_think` is false.
pub fn apply_thinking_sampling_defaults(body: &mut serde_json::Value, has_think: bool) {
    if !has_think {
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if !obj.contains_key("temperature") {
        obj.insert(
            "temperature".into(),
            serde_json::Value::from(THINK_DEFAULT_TEMPERATURE),
        );
    }
    if !obj.contains_key("top_p") {
        obj.insert("top_p".into(), serde_json::Value::from(THINK_DEFAULT_TOP_P));
    }
    if !obj.contains_key("top_k") {
        obj.insert("top_k".into(), serde_json::Value::from(THINK_DEFAULT_TOP_K));
    }
    // Only seed presence_penalty if the client supplied no repetition control
    // at all — otherwise we'd stack penalties (oMLX derives repetition_penalty
    // from presence_penalty, so seeding it when the client already set
    // repetition_penalty would be ignored anyway, but we stay explicit).
    let has_any_penalty = obj.contains_key("presence_penalty")
        || obj.contains_key("frequency_penalty")
        || obj.contains_key("repetition_penalty");
    if !has_any_penalty {
        obj.insert(
            "presence_penalty".into(),
            serde_json::Value::from(THINK_DEFAULT_PRESENCE_PENALTY),
        );
    }
}

/// Extract `<think>...</think>` content from inline text.
/// Returns (reasoning_content, clean_content).
///
/// Used when engines (llama.cpp, SGLang) embed thinking inside the
/// content field rather than using a dedicated `reasoning_content` field.
pub fn extract_think_tags(content: &str) -> (Option<String>, String) {
    if let Some(start) = content.find("<think>")
        && let Some(end) = content.find("</think>")
    {
        let think_start = start + "<think>".len();
        let reasoning = content[think_start..end].trim().to_string();
        let clean = format!(
            "{}{}",
            &content[..start],
            &content[end + "</think>".len()..]
        )
        .trim()
        .to_string();

        debug!(
            reasoning_len = reasoning.len(),
            content_len = clean.len(),
            "Extracted think tags"
        );

        return (
            if reasoning.is_empty() {
                None
            } else {
                Some(reasoning)
            },
            clean,
        );
    }
    (None, content.to_string())
}

/// Inject `reasoning_content` field into a non-streaming response JSON.
/// Modifies the response in-place if think tags are found in the content.
pub fn inject_reasoning_content(response_json: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(response_json) else {
        return response_json.to_string();
    };

    if let Some(choices) = value.get_mut("choices").and_then(|c| c.as_array_mut()) {
        for choice in choices.iter_mut() {
            if let Some(message) = choice.get_mut("message")
                && let Some(content) = message.get("content").and_then(|c| c.as_str())
            {
                let (reasoning, clean) = extract_think_tags(content);
                if let Some(reasoning) = reasoning {
                    message["content"] = serde_json::Value::String(clean);
                    message["reasoning_content"] = serde_json::Value::String(reasoning);
                }
            }
            // If engine already provides reasoning_content, pass it through
        }
    }

    serde_json::to_string(&value).unwrap_or_else(|_| response_json.to_string())
}

/// Inject `reasoning_content` into a streaming SSE delta chunk.
/// Handles the `data: {...}` format from SSE.
pub fn inject_reasoning_content_delta(sse_line: &str) -> String {
    let data = if let Some(stripped) = sse_line.strip_prefix("data: ") {
        stripped
    } else {
        return sse_line.to_string();
    };

    // Skip [DONE] sentinel
    if data.trim() == "[DONE]" {
        return sse_line.to_string();
    }

    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(data) else {
        return sse_line.to_string();
    };

    if let Some(choices) = value.get_mut("choices").and_then(|c| c.as_array_mut()) {
        for choice in choices.iter_mut() {
            if let Some(delta) = choice.get_mut("delta")
                && let Some(content) = delta.get("content").and_then(|c| c.as_str())
            {
                let (reasoning, clean) = extract_think_tags(content);
                if let Some(reasoning) = reasoning {
                    delta["content"] = serde_json::Value::String(clean);
                    delta["reasoning_content"] = serde_json::Value::String(reasoning);
                }
            }
            // Pass through native reasoning_content from the engine
        }
    }

    format!(
        "data: {}",
        serde_json::to_string(&value).unwrap_or_else(|_| data.to_string())
    )
}

/// Read a top-level `enable_thinking`, the field of other servers, as `think`.
/// It never reaches an engine: llama.cpp ignores it, and oMLX answers 400 when
/// `chat_template_kwargs` says it as well. `think` and the kwargs win over it.
fn enable_thinking_as_think(body: &mut serde_json::Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let Some(wanted) = obj.remove("enable_thinking").filter(|v| v.is_boolean()) else {
        return;
    };
    let said = obj
        .get("chat_template_kwargs")
        .is_some_and(|k| k.get("enable_thinking").is_some())
        || obj.get("think").is_some_and(|v| !v.is_null());
    if !said {
        obj.insert("think".into(), wanted);
    }
}

/// Check if the effective thinking mode is enabled, considering both
/// the Ollama-standard `think` field and the explicit `chat_template_kwargs`.
pub fn request_has_think(body: &serde_json::Value) -> bool {
    // Explicit chat_template_kwargs takes precedence
    if let Some(enabled) = body
        .get("chat_template_kwargs")
        .and_then(|k| k.get("enable_thinking"))
        .and_then(|v| v.as_bool())
    {
        return enabled;
    }
    // Ollama-standard top-level field
    body.get("think").and_then(|v| v.as_bool()).unwrap_or(false)
}

/// Engine-aware think-mode translation. Must be called AFTER `request_has_think` captures
/// the original client intent, as this function removes the `think` field from the body.
///
/// **oMLX** — only `enable_thinking: false` is safe to forward. `enable_thinking: true`
/// activates oMLX's extended thinking mode which bypasses the model's generation budget
/// and causes non-deterministic infinite loops. Confirmed by live engine testing:
///   • `enable_thinking: true`  → infinite loop — NEVER send
///   • `enable_thinking: false` → 0 reasoning tokens, terminates cleanly ✓
///   • no flag                  → natural (template-default) reasoning — unbounded on
///                                template-default-thinking Qwen3, causing truncated
///                                reasoning echoed as answer / blanks
///
/// Effective intent → oMLX action (thinking-capable models):
///   • `Some(false)` → `enable_thinking:false` (suppress)
///   • `Some(true)`  → omit flag (natural reasoning; only bounded path is the orchestrator)
///   • `None`        → `enable_thinking:false` (Fix #3c parity — thinking is opt-in)
///
/// The `<nothink>` prefix approach was also tested empirically and does NOT work —
/// oMLX renders the partial assistant message as a completed turn then generates a
/// fresh response with full reasoning regardless.
///
/// **llamacpp / sglang** — both engines use HF Jinja templates, budget-bounded and safe.
/// The top-level `think` field always overrides any existing `chat_template_kwargs`.
///
/// **Effective intent**: top-level `think` field > `chat_template_kwargs.enable_thinking`.
/// If only the kwargs form is present (direct send), that intent is honoured.
pub fn apply_think_for_engine(
    body: &mut serde_json::Value,
    engine_id: &str,
    model_caps: Option<&ModelCapabilities>,
) {
    // Capture think intent from both sources BEFORE any mutation.
    // Top-level `think` field takes precedence over chat_template_kwargs.enable_thinking.
    // We read kwargs NOW (before stripping) so a bare `enable_thinking: false` in kwargs
    // (no `think` field) is not silently lost — that is a meaningful suppress request.
    let think_from_field = body.as_object_mut().and_then(|obj| obj.remove("think"));
    let think_bool_from_field = think_from_field.as_ref().and_then(|v| v.as_bool());

    let think_bool_from_kwargs = body
        .get("chat_template_kwargs")
        .and_then(|k| k.get("enable_thinking"))
        .and_then(|v| v.as_bool());

    // Effective intent: field wins; fall back to kwargs; None = absent
    let effective_think: Option<bool> = think_bool_from_field.or(think_bool_from_kwargs);

    match engine_id {
        "omlx" => {
            // Strip enable_thinking first — re-apply precisely below.
            if let Some(obj) = body.as_object_mut() {
                if let Some(kwargs) = obj
                    .get_mut("chat_template_kwargs")
                    .and_then(|k| k.as_object_mut())
                {
                    kwargs.remove("enable_thinking");
                }
                let empty = obj
                    .get("chat_template_kwargs")
                    .and_then(|k| k.as_object())
                    .map(|m| m.is_empty())
                    .unwrap_or(false);
                if empty {
                    obj.remove("chat_template_kwargs");
                }

                // Strip num_ctx — it's an Ollama-specific context-window parameter.
                // oMLX uses the OpenAI API and doesn't understand it; context length
                // is set at model-load time, not per-request. Forwarding it is a noop
                // at best, and may interact with oMLX's generation budget at worst.
                obj.remove("num_ctx");

                // ── Penalty translation (oMLX only) ───────────────────────────────
                // oMLX (mlx-lm) silently ignores the OpenAI `frequency_penalty` and
                // `presence_penalty` fields — they are accepted without error but have
                // no effect on generation. The engine-native equivalent is
                // `repetition_penalty` (multiplicative: 1.0 = neutral, >1.0 = penalise).
                //
                // LMForge translates to honour the OpenAI contract for all clients.
                // Formula (documented approximation — exact OpenAI math requires
                // per-token state inside the inference loop):
                //
                //   repetition_penalty = clamp(1.0 + (freq + pres) × 0.33, 1.0, 1.3)
                //
                // Rules:
                //   • Only derive if at least one penalty is non-zero.
                //   • If the client already set `repetition_penalty` explicitly, that
                //     value wins — no override.
                //   • Both OpenAI params are removed after translation; leaving them
                //     would mislead engine logs and future readers.
                //   • llamacpp/SGLang support these natively — no translation there.
                {
                    let freq = obj
                        .get("frequency_penalty")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let pres = obj
                        .get("presence_penalty")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let client_rep = obj.contains_key("repetition_penalty");

                    if (freq > 0.0 || pres > 0.0) && !client_rep {
                        let derived = (1.0_f64 + (freq + pres) * 0.33).clamp(1.0, 1.3);
                        debug!(
                            frequency_penalty = freq,
                            presence_penalty = pres,
                            derived_repetition_penalty = derived,
                            "Derived repetition_penalty from OpenAI penalty params for oMLX"
                        );
                        obj.insert(
                            "repetition_penalty".to_string(),
                            serde_json::Value::from(derived),
                        );
                    }
                    // Always remove — oMLX ignores them, and leaving them pollutes the body.
                    obj.remove("frequency_penalty");
                    obj.remove("presence_penalty");
                }
            }

            match effective_think {
                Some(false) => {
                    // Suppress reasoning — only needed for thinking-capable models.
                    // Non-thinking models (Gemma, Llama, Phi) never generate <think> tokens.
                    let is_thinking = model_caps.map(|c| c.thinking).unwrap_or(false);
                    if is_thinking && let Some(obj) = body.as_object_mut() {
                        let kwargs = obj
                            .entry("chat_template_kwargs")
                            .or_insert_with(|| serde_json::json!({}));
                        if let Some(map) = kwargs.as_object_mut() {
                            map.insert(
                                "enable_thinking".to_string(),
                                serde_json::Value::Bool(false),
                            );
                        }
                    }
                }
                Some(true) => {
                    // think:true → omit enable_thinking flag; natural reasoning applies.
                    // enable_thinking:true is NEVER forwarded to oMLX (infinite-loop risk).
                    //
                    // Advisory: Qwen3 models require temperature >= 0.6 in thinking mode.
                    // Low temperature (< 0.6) causes deterministic repetition loops in reasoning.
                    // LMForge does NOT override the client's temperature — it is the client's
                    // responsibility to set the correct temperature for the model and mode.
                    // DocIntel should use a separate `llm_thinking_temperature` setting (>= 0.6).
                    //
                    // We log a warning here so operators can diagnose repetition loops in logs.
                    let is_thinking = model_caps.map(|c| c.thinking).unwrap_or(false);
                    if is_thinking && let Some(obj) = body.as_object_mut() {
                        let current_temp = obj
                            .get("temperature")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(1.0);

                        if current_temp < 0.6 {
                            warn!(
                                current_temp,
                                recommended_minimum = 0.6,
                                "temperature below recommended minimum for Qwen3 thinking mode — \
                                     repetition loops are likely. Set llm_thinking_temperature >= 0.6 \
                                     in the calling client. LMForge will NOT override the client value."
                            );
                        }
                    }
                }
                None => {
                    // Fix #3c (oMLX parity): no think intent from any source + thinking-capable
                    // model. Several Qwen chat templates default enable_thinking=true, so with
                    // no flag the model reasons unprompted, truncates at max_tokens, and oMLX
                    // echoes the whole reasoning as the answer (reasoning==content dup) or emits
                    // a blank. `enable_thinking:false` is empirically confirmed to suppress
                    // reasoning cleanly on oMLX (0 reasoning tokens), so make thinking opt-in —
                    // matching the llamacpp/sglang path. Native-reasoning models ignore the flag
                    // (bounded instead by the budget floor + echo dedup), so this is a safe no-op
                    // there. enable_thinking:true is NEVER forwarded to oMLX.
                    let is_thinking = model_caps.map(|c| c.thinking).unwrap_or(false);
                    if is_thinking && let Some(obj) = body.as_object_mut() {
                        debug!(
                            "Fix #3c (oMLX): no think intent on thinking model — injecting enable_thinking:false"
                        );
                        let kwargs = obj
                            .entry("chat_template_kwargs")
                            .or_insert_with(|| serde_json::json!({}));
                        if let Some(map) = kwargs.as_object_mut() {
                            map.insert(
                                "enable_thinking".to_string(),
                                serde_json::Value::Bool(false),
                            );
                        }
                    }
                }
            }
        }

        "llamacpp" | "sglang" => {
            // If explicit `think` field given, set/override enable_thinking (field always wins).
            // If only kwargs form was sent directly, leave it as-is (already correct form).
            if let Some(think) = think_bool_from_field
                && let Some(obj) = body.as_object_mut()
            {
                let kwargs = obj
                    .entry("chat_template_kwargs")
                    .or_insert_with(|| serde_json::json!({}));
                if let Some(map) = kwargs.as_object_mut() {
                    map.insert(
                        "enable_thinking".to_string(),
                        serde_json::Value::Bool(think),
                    );
                }
            } else if think_bool_from_field.is_none()
                && think_bool_from_kwargs.is_none()
                && model_caps.map(|c| c.thinking).unwrap_or(false)
            {
                // Fix #3: no think intent from any source + thinking-capable model.
                // Without an explicit flag, the Qwen3 HF Jinja template defaults to
                // enable_thinking=true → the model reasons until max_tokens with no
                // answer ("blank reply bug", baseline linux-x86_64-cpu run 972dc63).
                // Inject enable_thinking:false to make thinking opt-in on these engines.
                debug!(
                    "Fix #3: no think intent on thinking model — injecting enable_thinking:false"
                );
                if let Some(obj) = body.as_object_mut() {
                    let kwargs = obj
                        .entry("chat_template_kwargs")
                        .or_insert_with(|| serde_json::json!({}));
                    if let Some(map) = kwargs.as_object_mut() {
                        map.insert(
                            "enable_thinking".to_string(),
                            serde_json::Value::Bool(false),
                        );
                    }
                }
            }
        }

        _ => {
            debug!(
                engine_id,
                "Unknown engine ID in apply_think_for_engine — stripping think field only"
            );
        }
    }
}

/// Extract and validate `thinking_budget` from the request body.
///
/// Returns `Some(n)` where `n > 0` if the field is present and positive.
/// Returns `None` if absent, zero, or non-positive.
///
/// The field is NOT removed here — the caller (route handler) is responsible
/// for stripping it from the body before forwarding to the engine, since the
/// engine has no concept of `thinking_budget`.
pub fn extract_thinking_budget(body: &serde_json::Value) -> Option<u32> {
    body.get("thinking_budget")
        .and_then(|v| v.as_u64())
        .filter(|&n| n > 0)
        .map(|n| n as u32)
}

/// Extracts `stream_reasoning_deltas` from the `extra_body` or root.
/// Returns false if not present or not a boolean. This is a read-only
/// operation; it does not remove the field from the request body.
pub fn extract_stream_reasoning_deltas(body: &serde_json::Value) -> bool {
    if let Some(extra) = body.get("extra_body")
        && let Some(v) = extra
            .get("stream_reasoning_deltas")
            .and_then(|v| v.as_bool())
    {
        return v;
    }
    body.get("stream_reasoning_deltas")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_think_in_response_moves_tags_to_reasoning() {
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"<think>step by step</think>The answer is 42."},"finish_reason":"stop"}]}"#;
        let out = split_think_in_response(resp).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let msg = &v["choices"][0]["message"];
        assert_eq!(msg["reasoning_content"], "step by step");
        assert_eq!(msg["content"], "The answer is 42.");
    }

    #[test]
    fn split_think_in_response_unterminated_becomes_reasoning() {
        // finish=length mid-think: everything after <think> is reasoning,
        // content ends up empty (mirrors the streaming splitter's flush).
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"<think>still going and going"},"finish_reason":"length"}]}"#;
        let out = split_think_in_response(resp).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let msg = &v["choices"][0]["message"];
        assert_eq!(msg["reasoning_content"], "still going and going");
        assert_eq!(msg["content"], "");
    }

    #[test]
    fn split_think_in_response_no_tags_is_noop() {
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"plain answer"},"finish_reason":"stop"}]}"#;
        assert!(split_think_in_response(resp).is_none());
    }

    #[test]
    fn test_extract_think_tags_with_thinking() {
        let content = "<think>Let me work through this step by step.</think>The answer is 42.";
        let (reasoning, clean) = extract_think_tags(content);
        assert_eq!(reasoning.unwrap(), "Let me work through this step by step.");
        assert_eq!(clean, "The answer is 42.");
    }

    #[test]
    fn test_extract_think_tags_no_thinking() {
        let content = "The answer is 42.";
        let (reasoning, clean) = extract_think_tags(content);
        assert!(reasoning.is_none());
        assert_eq!(clean, "The answer is 42.");
    }

    #[test]
    fn test_extract_think_tags_empty_think() {
        let content = "<think></think>The answer is 42.";
        let (reasoning, clean) = extract_think_tags(content);
        assert!(reasoning.is_none());
        assert_eq!(clean, "The answer is 42.");
    }

    #[test]
    fn test_inject_reasoning_content() {
        let response = r#"{"choices":[{"message":{"role":"assistant","content":"<think>step 1</think>The answer."}}]}"#;
        let result = inject_reasoning_content(response);
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["choices"][0]["message"]["content"], "The answer.");
        assert_eq!(
            parsed["choices"][0]["message"]["reasoning_content"],
            "step 1"
        );
    }

    #[test]
    fn test_inject_reasoning_content_no_think() {
        let response = r#"{"choices":[{"message":{"role":"assistant","content":"Hello!"}}]}"#;
        let result = inject_reasoning_content(response);
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["choices"][0]["message"]["content"], "Hello!");
        assert!(parsed["choices"][0]["message"]["reasoning_content"].is_null());
    }

    #[test]
    fn test_inject_reasoning_delta() {
        let line =
            r#"data: {"choices":[{"delta":{"content":"<think>reasoning here</think>answer"}}]}"#;
        let result = inject_reasoning_content_delta(line);
        let data = result.strip_prefix("data: ").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(parsed["choices"][0]["delta"]["content"], "answer");
        assert_eq!(
            parsed["choices"][0]["delta"]["reasoning_content"],
            "reasoning here"
        );
    }

    #[test]
    fn test_inject_reasoning_delta_done() {
        let line = "data: [DONE]";
        assert_eq!(inject_reasoning_content_delta(line), line);
    }

    #[test]
    fn test_request_has_think_top_level() {
        let body = serde_json::json!({"model": "test", "think": true});
        assert!(request_has_think(&body));

        let body = serde_json::json!({"model": "test"});
        assert!(!request_has_think(&body));

        let body = serde_json::json!({"model": "test", "think": false});
        assert!(!request_has_think(&body));
    }

    #[test]
    fn test_request_has_think_via_kwargs() {
        let body =
            serde_json::json!({"model": "test", "chat_template_kwargs": {"enable_thinking": true}});
        assert!(request_has_think(&body));

        // chat_template_kwargs takes precedence over think
        let body = serde_json::json!({"model": "test", "think": false, "chat_template_kwargs": {"enable_thinking": true}});
        assert!(request_has_think(&body));
    }

    #[test]
    fn enable_thinking_means_the_same_as_think_on_every_engine() {
        for engine in ["llamacpp", "omlx", "sglang"] {
            for wanted in [true, false] {
                let base = serde_json::json!({"model": "test", "messages": []});
                let (mut theirs, mut ours) = (base.clone(), base);
                theirs["enable_thinking"] = wanted.into();
                ours["think"] = wanted.into();
                let a = prepare_request(&mut theirs, engine, Some(&thinking_caps()));
                let b = prepare_request(&mut ours, engine, Some(&thinking_caps()));
                assert_eq!(a.has_think, wanted, "{engine}");
                assert_eq!(a.can_use_budget, b.can_use_budget, "{engine}");
                assert_eq!(theirs, ours, "{engine}");
                assert!(theirs.get("enable_thinking").is_none(), "{engine}");
            }
        }
    }

    #[test]
    fn think_and_the_template_kwargs_win_over_enable_thinking() {
        for (said, expected) in [
            (serde_json::json!({"think": false}), false),
            (
                serde_json::json!({"chat_template_kwargs": {"enable_thinking": false}}),
                false,
            ),
            (serde_json::json!({"think": null}), true),
        ] {
            let mut body = said.clone();
            body["enable_thinking"] = true.into();
            let ctx = prepare_request(&mut body, "llamacpp", Some(&thinking_caps()));
            assert_eq!(ctx.has_think, expected, "{said}");
        }
    }

    fn thinking_caps() -> ModelCapabilities {
        ModelCapabilities {
            chat: true,
            thinking: true,
            ..Default::default()
        }
    }

    fn non_thinking_caps() -> ModelCapabilities {
        ModelCapabilities {
            chat: true,
            ..Default::default()
        }
    }

    // ── oMLX case 1: think:true, thinking model → no flag ────────────────────

    #[test]
    fn test_omlx_think_true_thinking_model_no_flag() {
        let mut body = serde_json::json!({
            "model": "test",
            "messages": [{"role": "user", "content": "hi"}],
            "think": true
        });
        apply_think_for_engine(&mut body, "omlx", Some(&thinking_caps()));
        assert!(body.get("think").is_none());
        assert!(
            body.get("chat_template_kwargs").is_none(),
            "enable_thinking:true must NEVER reach oMLX"
        );
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    }

    // ── oMLX case 2: think:true, non-thinking model → no flag ────────────────

    #[test]
    fn test_omlx_think_true_non_thinking_model_no_flag() {
        let mut body = serde_json::json!({
            "model": "test", "messages": [], "think": true
        });
        apply_think_for_engine(&mut body, "omlx", Some(&non_thinking_caps()));
        assert!(body.get("think").is_none());
        assert!(body.get("chat_template_kwargs").is_none());
    }

    // ── oMLX case 3: think:false, thinking model → enable_thinking:false ─────
    // Confirmed by direct engine test: 0 reasoning tokens, clean termination.

    #[test]
    fn test_omlx_think_false_thinking_model_sends_enable_thinking_false() {
        let mut body = serde_json::json!({
            "model": "test",
            "messages": [{"role": "user", "content": "hi"}],
            "think": false
        });
        apply_think_for_engine(&mut body, "omlx", Some(&thinking_caps()));
        assert!(body.get("think").is_none());
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"], false,
            "enable_thinking:false must be forwarded — empirically confirmed to suppress reasoning"
        );
        // No <nothink> prefix — tested empirically, does NOT suppress reasoning on oMLX
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    }

    // ── oMLX case 4: think:false, non-thinking model → no flag ───────────────

    #[test]
    fn test_omlx_think_false_non_thinking_model_no_flag() {
        let mut body = serde_json::json!({
            "model": "test", "messages": [], "think": false
        });
        apply_think_for_engine(&mut body, "omlx", Some(&non_thinking_caps()));
        assert!(body.get("think").is_none());
        assert!(
            body.get("chat_template_kwargs").is_none(),
            "non-thinking model: enable_thinking flag is irrelevant"
        );
    }

    // ── oMLX case 5: no think field ──────────────────────────────────────────
    // Fix #3c parity: thinking-capable model → enable_thinking:false (opt-in);
    // non-thinking model → flag is irrelevant, so none is added.

    #[test]
    fn test_omlx_no_think_field_thinking_model_suppresses() {
        let mut body = serde_json::json!({"model": "test", "messages": []});
        apply_think_for_engine(&mut body, "omlx", Some(&thinking_caps()));
        assert!(body.get("think").is_none());
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"], false,
            "Fix #3c: no think intent on thinking model must inject enable_thinking:false"
        );
    }

    #[test]
    fn test_omlx_no_think_field_non_thinking_model_no_flag() {
        let mut body = serde_json::json!({"model": "test", "messages": []});
        apply_think_for_engine(&mut body, "omlx", Some(&non_thinking_caps()));
        assert!(body.get("think").is_none());
        assert!(body.get("chat_template_kwargs").is_none());
    }

    // ── oMLX case 6: direct kwargs.enable_thinking:true → strip (dangerous) ──

    #[test]
    fn test_omlx_direct_kwargs_enable_thinking_true_stripped() {
        let mut body = serde_json::json!({
            "model": "test", "messages": [],
            "chat_template_kwargs": {"enable_thinking": true}
        });
        apply_think_for_engine(&mut body, "omlx", Some(&thinking_caps()));
        assert!(
            body.get("chat_template_kwargs").is_none(),
            "enable_thinking:true sent directly must be stripped (infinite loop risk)"
        );
    }

    // ── oMLX case 7: direct kwargs.enable_thinking:false → preserve ──────────
    // Client intent is to suppress reasoning; effective_think = Some(false).

    #[test]
    fn test_omlx_direct_kwargs_enable_thinking_false_preserved() {
        let mut body = serde_json::json!({
            "model": "test", "messages": [],
            "chat_template_kwargs": {"enable_thinking": false}
        });
        apply_think_for_engine(&mut body, "omlx", Some(&thinking_caps()));
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"], false,
            "enable_thinking:false sent directly must be honoured"
        );
    }

    // ── oMLX: other kwargs preserved when enable_thinking is stripped ─────────

    #[test]
    fn test_omlx_strips_enable_thinking_preserves_other_kwargs() {
        let mut body = serde_json::json!({
            "model": "test", "messages": [],
            "chat_template_kwargs": {"enable_thinking": true, "other_key": "value"}
        });
        apply_think_for_engine(&mut body, "omlx", None);
        assert!(
            body["chat_template_kwargs"]
                .get("enable_thinking")
                .is_none()
        );
        assert_eq!(body["chat_template_kwargs"]["other_key"], "value");
    }

    // ── oMLX: unknown caps (model not in index) → no flag ────────────────────

    #[test]
    fn test_omlx_think_false_unknown_caps_no_flag() {
        let mut body = serde_json::json!({"model": "test", "messages": [], "think": false});
        apply_think_for_engine(&mut body, "omlx", None);
        // model_caps = None → unwrap_or(false) → not a thinking model → no flag injected
        assert!(body.get("chat_template_kwargs").is_none());
    }

    // ── llamacpp / sglang case 8: think:true → enable_thinking:true ──────────

    #[test]
    fn test_llamacpp_think_true_sets_enable_thinking() {
        let mut body = serde_json::json!({"model": "test", "messages": [], "think": true});
        apply_think_for_engine(&mut body, "llamacpp", Some(&thinking_caps()));
        assert!(body.get("think").is_none());
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
    }

    // ── llamacpp / sglang case 9: think:false → enable_thinking:false ─────────

    #[test]
    fn test_llamacpp_think_false_sets_enable_thinking_false() {
        let mut body = serde_json::json!({"model": "test", "think": false});
        apply_think_for_engine(&mut body, "llamacpp", None);
        assert!(body.get("think").is_none());
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
    }

    // ── llamacpp / sglang case 10: think field overrides existing kwargs ──────
    // think:false field + existing kwargs:true → false wins (field always wins).

    #[test]
    fn test_llamacpp_think_field_overrides_existing_kwargs() {
        let mut body = serde_json::json!({
            "model": "test", "think": false,
            "chat_template_kwargs": {"enable_thinking": true}
        });
        apply_think_for_engine(&mut body, "llamacpp", None);
        assert!(body.get("think").is_none());
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"], false,
            "explicit think field must override existing kwargs.enable_thinking"
        );
    }

    // ── llamacpp / sglang case 11: no think field, kwargs present → pass through

    #[test]
    fn test_llamacpp_no_think_field_preserves_existing_kwargs() {
        let mut body = serde_json::json!({
            "model": "test",
            "chat_template_kwargs": {"enable_thinking": false}
        });
        apply_think_for_engine(&mut body, "llamacpp", None);
        assert!(body.get("think").is_none());
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"], false,
            "no think field: existing kwargs pass through unchanged"
        );
    }

    #[test]
    fn test_sglang_think_true_sets_enable_thinking() {
        let mut body = serde_json::json!({"model": "test", "think": true});
        apply_think_for_engine(&mut body, "sglang", None);
        assert!(body.get("think").is_none());
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
    }

    // ── Fix #3: plain-client enable_thinking:false default ───────────────────
    // Without an explicit think flag, the Qwen3 HF Jinja template on llamacpp/
    // sglang defaults to enable_thinking=true → model reasons until max_tokens
    // with no answer (the "blank reply bug"). Fix #3 injects enable_thinking:false
    // so thinking is opt-in (only when the client sends think:true).
    //
    // oMLX is unaffected: it uses model-weights natural reasoning when no flag
    // is set, which is bounded and safe (no template defaulting).

    #[test]
    fn test_llamacpp_no_think_intent_thinking_model_injects_false() {
        let mut body = serde_json::json!({
            "model": "test",
            "messages": [{"role": "user", "content": "hi"}]
        });
        apply_think_for_engine(&mut body, "llamacpp", Some(&thinking_caps()));
        assert!(body.get("think").is_none());
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"], false,
            "Fix #3: no think intent on thinking model must inject enable_thinking:false"
        );
    }

    #[test]
    fn test_sglang_no_think_intent_thinking_model_injects_false() {
        let mut body = serde_json::json!({
            "model": "test",
            "messages": [{"role": "user", "content": "hi"}]
        });
        apply_think_for_engine(&mut body, "sglang", Some(&thinking_caps()));
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"], false,
            "Fix #3: sglang mirrors llamacpp behaviour"
        );
    }

    #[test]
    fn test_llamacpp_no_think_intent_non_thinking_model_no_flag() {
        // Fix #3 only fires for models with thinking capability.
        let mut body = serde_json::json!({
            "model": "test",
            "messages": [{"role": "user", "content": "hi"}]
        });
        apply_think_for_engine(&mut body, "llamacpp", Some(&non_thinking_caps()));
        assert!(body.get("think").is_none());
        assert!(
            body.get("chat_template_kwargs").is_none(),
            "non-thinking model: Fix #3 must not inject the flag"
        );
    }

    #[test]
    fn test_omlx_no_think_intent_thinking_model_injects_false() {
        // Fix #3c parity: oMLX with no think intent on a thinking-capable model
        // must inject enable_thinking:false so template-default-thinking models
        // don't reason unprompted, truncate, and echo reasoning as the answer.
        let mut body = serde_json::json!({
            "model": "test",
            "messages": [{"role": "user", "content": "hi"}]
        });
        apply_think_for_engine(&mut body, "omlx", Some(&thinking_caps()));
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"], false,
            "oMLX no-think-intent on a thinking model must inject enable_thinking:false (Fix #3c)"
        );
    }

    // ── oMLX: temperature advisory (warn-only, no modification) ──────────────

    #[test]
    fn test_omlx_think_true_does_not_modify_low_temperature() {
        // LMForge must NOT clamp or override temperature — that belongs to the client.
        // Qwen3's 0.6 minimum is model-specific; applying it universally would break
        // other thinking models. We warn in logs but leave the value untouched.
        let caps = crate::model::index::ModelCapabilities {
            chat: true,
            thinking: true,
            ..Default::default()
        };
        let mut body = serde_json::json!({
            "model": "qwen3.5:4b:4bit",
            "messages": [],
            "think": true,
            "temperature": 0.1
        });
        apply_think_for_engine(&mut body, "omlx", Some(&caps));
        // Temperature must be passed through exactly as sent by client
        let t = body["temperature"].as_f64().unwrap();
        assert!(
            (t - 0.1).abs() < 1e-9,
            "LMForge must not modify client temperature; expected 0.1, got {t}"
        );
        // presence_penalty must NOT be injected
        assert!(
            body.get("presence_penalty").is_none(),
            "LMForge must not inject presence_penalty — client owns sampling params"
        );
    }

    #[test]
    fn test_omlx_think_true_high_temperature_unchanged() {
        let caps = crate::model::index::ModelCapabilities {
            chat: true,
            thinking: true,
            ..Default::default()
        };
        let mut body = serde_json::json!({
            "model": "qwen3.5:4b:4bit",
            "messages": [],
            "think": true,
            "temperature": 0.8
        });
        apply_think_for_engine(&mut body, "omlx", Some(&caps));
        let t = body["temperature"].as_f64().unwrap();
        assert!(
            (t - 0.8).abs() < 1e-9,
            "High temperature must be left untouched, got {t}"
        );
    }

    // ── Part A: penalty translation (oMLX only) ───────────────────────────────

    #[test]
    fn test_omlx_derives_repetition_penalty_from_freq_penalty() {
        // frequency_penalty:0.3 → repetition_penalty ≈ 1.099
        let mut body = serde_json::json!({
            "model": "qwen3.5:4b:4bit",
            "messages": [],
            "frequency_penalty": 0.3
        });
        apply_think_for_engine(&mut body, "omlx", None);
        let rep = body["repetition_penalty"]
            .as_f64()
            .expect("repetition_penalty should be set");
        assert!((rep - 1.099).abs() < 0.001, "Expected ~1.099, got {rep}");
        // OpenAI params must be removed
        assert!(
            body.get("frequency_penalty").is_none(),
            "frequency_penalty must be removed"
        );
        assert!(
            body.get("presence_penalty").is_none(),
            "presence_penalty must be removed"
        );
    }

    #[test]
    fn test_omlx_derives_repetition_penalty_from_both_penalties() {
        // 0.3 + 0.3 = 0.6 × 0.33 = 0.198 → 1.198
        let mut body = serde_json::json!({
            "model": "qwen3.5:4b:4bit",
            "messages": [],
            "frequency_penalty": 0.3,
            "presence_penalty": 0.3
        });
        apply_think_for_engine(&mut body, "omlx", None);
        let rep = body["repetition_penalty"]
            .as_f64()
            .expect("repetition_penalty should be set");
        assert!((rep - 1.198).abs() < 0.001, "Expected ~1.198, got {rep}");
    }

    #[test]
    fn test_omlx_client_repetition_penalty_wins_over_derivation() {
        // Client explicitly sets repetition_penalty → must not be overridden
        let mut body = serde_json::json!({
            "model": "qwen3.5:4b:4bit",
            "messages": [],
            "frequency_penalty": 0.3,
            "repetition_penalty": 1.15
        });
        apply_think_for_engine(&mut body, "omlx", None);
        let rep = body["repetition_penalty"]
            .as_f64()
            .expect("repetition_penalty should be set");
        assert!(
            (rep - 1.15).abs() < 1e-9,
            "Client's explicit repetition_penalty must be preserved, got {rep}"
        );
    }

    #[test]
    fn test_omlx_zero_penalties_no_derivation() {
        // freq=0 pres=0 → no repetition_penalty should be added
        let mut body = serde_json::json!({
            "model": "qwen3.5:4b:4bit",
            "messages": [],
            "frequency_penalty": 0.0,
            "presence_penalty": 0.0
        });
        apply_think_for_engine(&mut body, "omlx", None);
        assert!(
            body.get("repetition_penalty").is_none(),
            "No repetition_penalty should be derived when both penalties are zero"
        );
        // OpenAI params still removed (they're useless for oMLX)
        assert!(body.get("frequency_penalty").is_none());
        assert!(body.get("presence_penalty").is_none());
    }

    #[test]
    fn test_omlx_clamped_at_1_3() {
        // Large frequency_penalty → clamped at 1.3
        let mut body = serde_json::json!({
            "model": "qwen3.5:4b:4bit",
            "messages": [],
            "frequency_penalty": 2.0
        });
        apply_think_for_engine(&mut body, "omlx", None);
        let rep = body["repetition_penalty"]
            .as_f64()
            .expect("repetition_penalty should be set");
        assert!(
            rep <= 1.3 + 1e-9,
            "repetition_penalty must be clamped at 1.3, got {rep}"
        );
    }

    #[test]
    fn test_llamacpp_freq_penalty_passes_through_unchanged() {
        // llamacpp supports frequency_penalty natively — no translation
        let mut body = serde_json::json!({
            "model": "llama3:8b",
            "messages": [],
            "frequency_penalty": 0.3,
            "presence_penalty": 0.2
        });
        apply_think_for_engine(&mut body, "llamacpp", None);
        assert_eq!(
            body["frequency_penalty"].as_f64().unwrap(),
            0.3,
            "frequency_penalty must pass through unchanged for llamacpp"
        );
        assert_eq!(
            body["presence_penalty"].as_f64().unwrap(),
            0.2,
            "presence_penalty must pass through unchanged for llamacpp"
        );
        assert!(
            body.get("repetition_penalty").is_none(),
            "No repetition_penalty should be derived for llamacpp"
        );
    }

    // ── thinking sampling defaults ────────────────────────────────────────────

    #[test]
    fn test_thinking_defaults_noop_when_not_think() {
        let mut body = serde_json::json!({"model": "x", "messages": []});
        apply_thinking_sampling_defaults(&mut body, false);
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
        assert!(body.get("presence_penalty").is_none());
    }

    #[test]
    fn test_thinking_defaults_fills_when_absent() {
        let mut body = serde_json::json!({"model": "x", "messages": [], "think": true});
        apply_thinking_sampling_defaults(&mut body, true);
        assert_eq!(body["temperature"], 0.6);
        assert_eq!(body["top_p"], 0.95);
        assert_eq!(body["top_k"], 20);
        assert_eq!(body["presence_penalty"], 0.3);
    }

    #[test]
    fn test_thinking_defaults_never_override_client() {
        let mut body = serde_json::json!({
            "model": "x", "messages": [], "think": true,
            "temperature": 0.2, "top_p": 0.8, "top_k": 5
        });
        apply_thinking_sampling_defaults(&mut body, true);
        assert_eq!(body["temperature"], 0.2, "client temperature must win");
        assert_eq!(body["top_p"], 0.8, "client top_p must win");
        assert_eq!(body["top_k"], 5, "client top_k must win");
    }

    #[test]
    fn test_thinking_defaults_no_penalty_stack() {
        // Client set repetition_penalty → we must NOT also seed presence_penalty.
        let mut body = serde_json::json!({
            "model": "x", "messages": [], "think": true, "repetition_penalty": 1.15
        });
        apply_thinking_sampling_defaults(&mut body, true);
        assert!(
            body.get("presence_penalty").is_none(),
            "must not seed presence_penalty when client already set a repetition control"
        );
        assert_eq!(body["repetition_penalty"], 1.15);
    }

    // ── Part B: extract_thinking_budget ───────────────────────────────────────

    #[test]
    fn test_extract_thinking_budget_present() {
        let body = serde_json::json!({"thinking_budget": 1024});
        assert_eq!(extract_thinking_budget(&body), Some(1024u32));
    }

    #[test]
    fn test_extract_thinking_budget_absent() {
        let body = serde_json::json!({"model": "test"});
        assert_eq!(extract_thinking_budget(&body), None);
    }

    #[test]
    fn test_extract_thinking_budget_zero_returns_none() {
        let body = serde_json::json!({"thinking_budget": 0});
        assert_eq!(extract_thinking_budget(&body), None);
    }

    #[test]
    fn test_extract_thinking_budget_does_not_remove_field() {
        // extract_thinking_budget must be read-only; removal is the caller's job
        let body = serde_json::json!({"thinking_budget": 512, "model": "test"});
        let _ = extract_thinking_budget(&body);
        assert!(
            body.get("thinking_budget").is_some(),
            "field must not be removed by extractor"
        );
    }

    // ── Part C: extract_stream_reasoning_deltas ─────────────────────────────

    #[test]
    fn test_extract_stream_reasoning_deltas_in_extra_body() {
        let body = serde_json::json!({
            "extra_body": {
                "stream_reasoning_deltas": true
            }
        });
        assert!(extract_stream_reasoning_deltas(&body));
    }

    #[test]
    fn test_extract_stream_reasoning_deltas_in_root() {
        let body = serde_json::json!({
            "stream_reasoning_deltas": true
        });
        assert!(extract_stream_reasoning_deltas(&body));
    }

    #[test]
    fn test_extract_stream_reasoning_deltas_absent() {
        let body = serde_json::json!({"model": "test"});
        assert!(!extract_stream_reasoning_deltas(&body));
    }

    #[test]
    fn test_extract_stream_reasoning_deltas_wrong_type() {
        let body = serde_json::json!({"stream_reasoning_deltas": "true"});
        assert!(!extract_stream_reasoning_deltas(&body));
    }

    // ── native-reasoning budget floor ─────────────────────────────────────────

    #[test]
    fn test_native_reasoning_floor_bumps_small_max_tokens() {
        let mut body = serde_json::json!({"model": "x", "messages": [], "max_tokens": 1024});
        let eff = apply_native_reasoning_budget_floor(&mut body, true, 1024);
        assert_eq!(eff, NATIVE_REASONING_MIN_TOKENS);
        assert_eq!(body["max_tokens"], NATIVE_REASONING_MIN_TOKENS);
    }

    #[test]
    fn test_native_reasoning_floor_never_lowers_larger_value() {
        let mut body = serde_json::json!({"model": "x", "messages": [], "max_tokens": 8192});
        let eff = apply_native_reasoning_budget_floor(&mut body, true, 8192);
        assert_eq!(eff, 8192);
        assert_eq!(
            body["max_tokens"], 8192,
            "client value above floor must be preserved"
        );
    }

    #[test]
    fn test_native_reasoning_floor_noop_for_non_native() {
        let mut body = serde_json::json!({"model": "x", "messages": [], "max_tokens": 256});
        let eff = apply_native_reasoning_budget_floor(&mut body, false, 256);
        assert_eq!(eff, 256);
        assert_eq!(
            body["max_tokens"], 256,
            "non-native models must not be floored"
        );
    }

    #[test]
    fn test_prepare_request_floors_native_reasoning() {
        let caps = ModelCapabilities {
            chat: true,
            thinking: true,
            native_reasoning: true,
            ..Default::default()
        };
        // think:false (off mode) — floor must still apply since these models reason regardless.
        let mut body = serde_json::json!({
            "model": "phi4:reasoning",
            "messages": [{"role": "user", "content": "hi"}],
            "think": false,
            "max_tokens": 1024
        });
        let ctx = prepare_request(&mut body, "omlx", Some(&caps));
        assert_eq!(ctx.original_max_tokens, NATIVE_REASONING_MIN_TOKENS);
        assert_eq!(body["max_tokens"], NATIVE_REASONING_MIN_TOKENS);
        assert!(ctx.is_native_reasoning);
    }
}
