# Shared LMForge live-API helpers for E2E scripts — source only.
[[ -n "${_LMFORGE_E2E_API_LOADED:-}" ]] && return 0
_LMFORGE_E2E_API_LOADED=1

_LIB_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=e2e-defaults.sh
source "$_LIB_DIR/e2e-defaults.sh"

e2e_apply_model_defaults

# ── health / binary ───────────────────────────────────────────────────────────

e2e_health_ok() {
    curl -sf --max-time "${E2E_HEALTH_TIMEOUT:-3}" "${LF_HOST}/health" >/dev/null 2>&1
}

e2e_wait_health() {
    local max="${1:-90}" i
    for (( i = 1; i <= max; i++ )); do
        e2e_health_ok && return 0
        sleep 1
    done
    return 1
}

e2e_resolve_bin() {
    local repo_root="${E2E_REPO_ROOT:-.}"
    if [[ -n "${LF_BIN:-}" && -x "$LF_BIN" ]]; then
        return 0
    fi
    local alt
    for alt in \
        "$repo_root/target/debug/lmforge" \
        "$repo_root/target/release/lmforge" \
        "$HOME/.local/bin/lmforge" \
        "$HOME/.cargo/bin/lmforge"; do
        if [[ -x "$alt" ]]; then
            LF_BIN="$alt"
            return 0
        fi
    done
    if command -v lmforge >/dev/null 2>&1; then
        LF_BIN="$(command -v lmforge)"
        return 0
    fi
    return 1
}

# ── models ────────────────────────────────────────────────────────────────────

e2e_model_installed() {
    local id="$1"
    curl -sf --max-time 5 "${LF_HOST}/lf/model/list" \
        | jq -e --arg id "$id" '.models[] | select(.id == $id)' >/dev/null 2>&1
}

# e2e_pull_if_needed MODEL REF_VAR_NAME  → sets ref to 1 if newly downloaded.
# Prints "<model> downloaded" / "<model> already present"; callers using $(...)
# must read that message, since the ref assignment dies with the subshell.
#
# `lmforge pull` prints a native indicatif progress bar to STDERR and the status
# lines ("already installed", …) to STDOUT. We capture stdout (for the
# "already installed" probe + caller's message) but route stderr to the
# controlling terminal so the real bar renders live — instead of being swallowed
# by command substitution. No tty (CI) → fold stderr into the captured temp.
e2e_pull_if_needed() {
    local model="$1" ref_name="$2" tmp rc
    tmp="$(mktemp)"
    if { true >/dev/tty; } 2>/dev/null; then
        if "${LF_BIN:?}" pull "$model" >"$tmp" 2>/dev/tty; then rc=0; else rc=$?; fi
    else
        if "${LF_BIN:?}" pull "$model" >"$tmp" 2>&1; then rc=0; else rc=$?; fi
    fi
    if [[ $rc -ne 0 ]]; then
        cat "$tmp"; rm -f "$tmp"; return 1
    fi
    if grep -q "already installed" "$tmp"; then
        echo "$model already present"
    else
        printf -v "$ref_name" '%s' "1"
        echo "$model downloaded"
    fi
    rm -f "$tmp"
}

e2e_wait_model_ready() {
    local id="$1" max="${2:-180}" i
    for (( i = 1; i <= max; i++ )); do
        if curl -sf "${LF_HOST}/lf/status" 2>/dev/null | jq -e --arg m "$id" \
            '.running_models[]? | select(.model_id == $m)' >/dev/null 2>&1; then
            return 0
        fi
        sleep 2
    done
    return 1
}

# Poll until a resident slot reports status=ready (handles post-burst warm-up).
e2e_wait_slot_ready() {
    local id="$1" max_secs="${2:-90}" i status
    for (( i = 1; i <= max_secs; i++ )); do
        status=$(curl -sf "${LF_HOST}/lf/status" 2>/dev/null | jq -r --arg m "$id" \
            '.running_models[]? | select(.model_id == $m) | .status // empty' | head -1)
        [[ "$status" == "ready" ]] && return 0
        [[ -z "$status" ]] && return 1
        sleep 1
    done
    return 1
}

# ── API calls (stdout = JSON body) ───────────────────────────────────────────

e2e_lf_status() { curl -sf "${LF_HOST}/lf/status"; }

e2e_engine_supports_rerank() {
    curl -sf "${LF_HOST}/lf/engines" 2>/dev/null | jq -r \
        '.engines[] | select(.active == true) | .supports_reranking' 2>/dev/null | head -1
}

# Echoes "true" when the given model is thinking-capable per its indexed caps.
e2e_model_thinking_capable() {
    local id="${1:-$CHAT_MODEL}"
    curl -sf "${LF_HOST}/lf/model/list" 2>/dev/null | jq -r --arg id "$id" \
        'if any(.models[]; .id == $id and .capabilities.thinking == true) then "true" else "false" end' \
        2>/dev/null | head -1
}

# think=true (top-level `think`), non-streaming → expect reasoning_content + answer.
e2e_api_chat_think_on() {
    local model="${1:-$CHAT_MODEL}" text="$2" max_tokens="${3:-512}"
    curl -sf --max-time "${E2E_CHAT_TIMEOUT:-180}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc --arg m "$model" --arg t "$text" --argjson n "$max_tokens" \
            '{model:$m,messages:[{role:"user",content:$t}],stream:false,max_tokens:$n,temperature:0.6,think:true}')"
}

# think=true + thinking_budget → two-call orchestrator (oMLX) / tag path → expect answer.
e2e_api_chat_think_budget() {
    local model="${1:-$CHAT_MODEL}" text="$2" max_tokens="${3:-512}" budget="${4:-256}"
    curl -sf --max-time "${E2E_CHAT_TIMEOUT:-180}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc --arg m "$model" --arg t "$text" --argjson n "$max_tokens" --argjson b "$budget" \
            '{model:$m,messages:[{role:"user",content:$t}],stream:false,max_tokens:$n,temperature:0.6,think:true,thinking_budget:$b}')"
}

e2e_api_embed() {
    local model="${1:-$EMBED_MODEL}" text="$2"
    curl -sf --max-time "${3:-180}" -X POST "${LF_HOST}/v1/embeddings" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc --arg m "$model" --arg t "$text" '{model:$m,input:$t}')"
}

e2e_api_embed_batch() {
    local model="${1:-$EMBED_MODEL}"; shift
    curl -sf --max-time "${E2E_EMBED_TIMEOUT:-90}" -X POST "${LF_HOST}/v1/embeddings" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc --arg m "$model" --argjson a "$(printf '%s\n' "$@" | jq -R . | jq -s .)" '{model:$m,input:$a}')"
}

e2e_api_chat() {
    local model="${1:-$CHAT_MODEL}" text="$2" max_tokens="${3:-${E2E_CHAT_MAX_TOKENS:-128}}"
    local payload
    if [[ "$model" == qwen3* ]]; then
        payload=$(jq -nc --arg m "$model" --arg t "$text" --argjson n "$max_tokens" \
            '{model:$m,messages:[{role:"user",content:$t}],stream:false,max_tokens:$n,temperature:0,chat_template_kwargs:{enable_thinking:false}}')
    else
        payload=$(jq -nc --arg m "$model" --arg t "$text" --argjson n "$max_tokens" \
            '{model:$m,messages:[{role:"user",content:$t}],stream:false,max_tokens:$n,temperature:0}')
    fi
    curl -sf --max-time "${E2E_CHAT_TIMEOUT:-180}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" -d "$payload"
}

e2e_api_chat_thinking_off() {
    local model="${1:-$CHAT_MODEL}" text="$2" max_tokens="${3:-64}"
    curl -sf --max-time "${E2E_CHAT_TIMEOUT:-120}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc \
            --arg m "$model" --arg t "$text" --argjson n "$max_tokens" \
            '{model:$m,messages:[{role:"user",content:$t}],stream:false,max_tokens:$n,temperature:0,chat_template_kwargs:{enable_thinking:false}}')"
}

e2e_api_chat_stream() {
    local model="${1:-$CHAT_MODEL}" text="$2" max_tokens="${3:-32}"
    curl -sN --max-time "${E2E_CHAT_TIMEOUT:-120}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc \
            --arg m "$model" --arg t "$text" --argjson n "$max_tokens" \
            '{model:$m,messages:[{role:"user",content:$t}],stream:true,max_tokens:$n,temperature:0}')"
}

# ── Batch 2 §2.2: tool calling / response_format ─────────────────────────────

# Single-function `tools` array for the round-trip probe (TC-E16). Kept as a
# fixed fixture (not a param) — the point is proving the plumbing works, not
# exercising arbitrary schemas.
e2e_tools_weather_json() {
    jq -nc '[{
        type: "function",
        function: {
            name: "get_weather",
            description: "Get the current weather for a city",
            parameters: {
                type: "object",
                properties: { location: { type: "string", description: "City name, e.g. Paris" } },
                required: ["location"]
            }
        }
    }]'
}

# `tool_choice` forces the call rather than hoping the prompt "strongly
# triggers" it — the plan's instruction is to prove the *path* works, and a
# forced choice is the deterministic way to do that (a model that ignores
# `tool_choice` entirely would be an engine defect, exactly what this test
# should catch). qwen3.5 models get `enable_thinking:false` (mirrors
# `e2e_api_chat`) so a `<think>` block can't precede/replace the tool call.
e2e_api_chat_tools() {
    local model="${1:-$CHAT_MODEL}" text="${2:-What is the weather in Paris? Use the get_weather tool.}" max_tokens="${3:-128}"
    local extra="{}"
    [[ "$model" == qwen3* ]] && extra='{"chat_template_kwargs":{"enable_thinking":false}}'
    curl -sf --max-time "${E2E_CHAT_TIMEOUT:-180}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc --arg m "$model" --arg t "$text" --argjson n "$max_tokens" \
            --argjson tools "$(e2e_tools_weather_json)" --argjson extra "$extra" \
            '{model:$m,messages:[{role:"user",content:$t}],stream:false,max_tokens:$n,temperature:0,
              tools:$tools,tool_choice:{type:"function",function:{name:"get_weather"}}} * $extra')"
}

e2e_api_chat_tools_stream() {
    local model="${1:-$CHAT_MODEL}" text="${2:-What is the weather in Paris? Use the get_weather tool.}" max_tokens="${3:-128}"
    local extra="{}"
    [[ "$model" == qwen3* ]] && extra='{"chat_template_kwargs":{"enable_thinking":false}}'
    curl -sN --max-time "${E2E_CHAT_TIMEOUT:-180}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc --arg m "$model" --arg t "$text" --argjson n "$max_tokens" \
            --argjson tools "$(e2e_tools_weather_json)" --argjson extra "$extra" \
            '{model:$m,messages:[{role:"user",content:$t}],stream:true,max_tokens:$n,temperature:0,
              tools:$tools,tool_choice:{type:"function",function:{name:"get_weather"}}} * $extra')"
}

# Accumulate `delta.tool_calls[0]` across a raw SSE text blob the same way
# `proxy.rs`'s Call-2 tool_call_map does: name arrives once, `arguments` is
# concatenated across chunks. Single-tool-call scope only (index 0) — matches
# the plan's "single simple function" test fixture. Prints "name<TAB>args".
e2e_extract_streamed_tool_call() {
    local sse="$1" line payload name="" args="" n a
    while IFS= read -r line; do
        payload="${line#data: }"
        [[ -z "$payload" || "$payload" == "[DONE]" ]] && continue
        n=$(printf '%s' "$payload" | jq -r '.choices[0].delta.tool_calls[0].function.name // empty' 2>/dev/null)
        a=$(printf '%s' "$payload" | jq -r '.choices[0].delta.tool_calls[0].function.arguments // empty' 2>/dev/null)
        [[ -n "$n" ]] && name="$n"
        [[ -n "$a" ]] && args+="$a"
    done <<< "$(printf '%s\n' "$sse" | grep '^data: ' || true)"
    printf '%s\t%s' "$name" "$args"
}

e2e_assert_tool_call_response() {
    local resp="$1" label="${2:-tools}" expected_name="${3:-get_weather}"
    local name args
    name=$(echo "$resp" | jq -r '.choices[0].message.tool_calls[0].function.name // ""' 2>/dev/null) \
        || { E2E_ASSERT_MSG="${label}: invalid JSON — ${resp:0:200}"; return 1; }
    if [[ "$name" != "$expected_name" ]]; then
        E2E_ASSERT_MSG="${label}: expected tool '${expected_name}', got '${name:-<none>}' — ${resp:0:200}"
        return 1
    fi
    args=$(echo "$resp" | jq -r '.choices[0].message.tool_calls[0].function.arguments // ""' 2>/dev/null)
    if ! echo "$args" | jq -e . >/dev/null 2>&1; then
        E2E_ASSERT_MSG="${label}: tool arguments not valid JSON: ${args}"
        return 1
    fi
    return 0
}

# `response_format: json_schema` round-trip probe (TC-E17). Small, strict
# schema with two required keys so the assertion can check both presence
# and structure, not just "is it JSON".
e2e_api_chat_json_schema() {
    local model="${1:-$CHAT_MODEL}"
    local text="${2:-Generate a JSON object describing a fictional person, with their name and age.}"
    local max_tokens="${3:-128}"
    local schema='{"type":"object","properties":{"name":{"type":"string"},"age":{"type":"integer"}},"required":["name","age"],"additionalProperties":false}'
    local extra="{}"
    [[ "$model" == qwen3* ]] && extra='{"chat_template_kwargs":{"enable_thinking":false}}'
    curl -sf --max-time "${E2E_CHAT_TIMEOUT:-180}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc --arg m "$model" --arg t "$text" --argjson n "$max_tokens" --argjson schema "$schema" --argjson extra "$extra" \
            '{model:$m,messages:[{role:"user",content:$t}],stream:false,max_tokens:$n,temperature:0,
              response_format:{type:"json_schema",json_schema:{name:"person",strict:true,schema:$schema}}} * $extra')"
}

e2e_assert_json_schema_response() {
    local resp="$1" label="${2:-json_schema}"
    local content
    content=$(echo "$resp" | jq -r '.choices[0].message.content // ""' 2>/dev/null) \
        || { E2E_ASSERT_MSG="${label}: invalid JSON — ${resp:0:200}"; return 1; }
    if [[ -z "${content// }" ]]; then
        E2E_ASSERT_MSG="${label}: empty content — ${resp:0:200}"
        return 1
    fi
    if ! echo "$content" | jq -e 'has("name") and has("age")' >/dev/null 2>&1; then
        E2E_ASSERT_MSG="${label}: content is not JSON matching the schema — ${content:0:200}"
        return 1
    fi
    return 0
}

# ── Batch 3 §3.1: /v1/responses ──────────────────────────────────────────────

# `reasoning.effort:"none"` maps to think:false (mirrors the qwen3
# `enable_thinking:false` the chat helpers send) so reasoning can't eat the
# token budget before any answer text is produced.
e2e_responses_payload() {
    local model="$1" text="$2" max_tokens="$3" stream="$4"
    jq -nc --arg m "$model" --arg t "$text" --argjson n "$max_tokens" --argjson s "$stream" \
        '{model:$m,input:$t,stream:$s,max_output_tokens:$n,temperature:0,reasoning:{effort:"none"}}'
}

e2e_api_responses() {
    local model="${1:-$CHAT_MODEL}" text="${2:-Say hello in one short sentence.}" max_tokens="${3:-${E2E_CHAT_MAX_TOKENS:-128}}"
    curl -sf --max-time "${E2E_CHAT_TIMEOUT:-180}" -X POST "${LF_HOST}/v1/responses" \
        -H "Content-Type: application/json" \
        -d "$(e2e_responses_payload "$model" "$text" "$max_tokens" false)"
}

e2e_api_responses_stream() {
    local model="${1:-$CHAT_MODEL}" text="${2:-Say hello in one short sentence.}" max_tokens="${3:-${E2E_CHAT_MAX_TOKENS:-128}}"
    curl -sN --max-time "${E2E_CHAT_TIMEOUT:-180}" -X POST "${LF_HOST}/v1/responses" \
        -H "Content-Type: application/json" \
        -d "$(e2e_responses_payload "$model" "$text" "$max_tokens" true)"
}

# Non-stream: status must be "completed" and the concatenated message
# output_text parts non-empty (the SDKs' `output_text` property).
e2e_assert_responses_response() {
    local resp="$1" label="${2:-responses}" status text
    status=$(echo "$resp" | jq -r '.status // ""' 2>/dev/null) \
        || { E2E_ASSERT_MSG="${label}: invalid JSON — ${resp:0:200}"; return 1; }
    if [[ "$status" != "completed" ]]; then
        E2E_ASSERT_MSG="${label}: status='${status}' (want completed) — ${resp:0:200}"
        return 1
    fi
    text=$(echo "$resp" | jq -r '[.output[]? | select(.type=="message") | .content[]? | select(.type=="output_text") | .text] | join("")' 2>/dev/null)
    if [[ -z "${text// }" ]]; then
        E2E_ASSERT_MSG="${label}: empty output_text — ${resp:0:200}"
        return 1
    fi
    return 0
}

# Prints the concatenated `response.output_text.delta` payloads from a raw SSE
# blob (each `data:` line is a full JSON event; no [DONE] sentinel).
e2e_extract_responses_stream_text() {
    local sse="$1"
    printf '%s\n' "$sse" | grep '^data: ' | sed 's/^data: //' \
        | jq -rj 'select(.type=="response.output_text.delta") | .delta' 2>/dev/null || true
}

e2e_api_vlm_text() {
    local model="${1:-$VLM_MODEL}" text="${2:-$E2E_VLM_TEXT}" max_tokens="${3:-${E2E_VLM_TEXT_MAX_TOKENS:-128}}"
    e2e_api_chat "$model" "$text" "$max_tokens"
}

e2e_api_vlm_image_remote() {
    local model="${1:-$VLM_MODEL}" url="${2:-$E2E_VLM_IMAGE_URL}" max_tokens="${3:-${E2E_VLM_IMAGE_MAX_TOKENS:-192}}"
    curl -sf --max-time "${E2E_VLM_TIMEOUT:-240}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc \
            --arg m "$model" --arg u "$url" --arg t "$E2E_VLM_REMOTE_PROMPT" --argjson n "$max_tokens" \
            '{model:$m,messages:[{role:"user",content:[
                {type:"text",text:$t},
                {type:"image_url",image_url:{url:$u}}
            ]}],max_tokens:$n,temperature:0}')"
}

e2e_api_vlm_image_base64() {
    local model="${1:-$VLM_MODEL}" b64="${2:-$E2E_RED_PNG_B64}" max_tokens="${3:-${E2E_VLM_IMAGE_MAX_TOKENS:-192}}"
    curl -sf --max-time "${E2E_VLM_TIMEOUT:-180}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc \
            --arg m "$model" --arg b "$b64" --arg t "$E2E_VLM_BASE64_PROMPT" --argjson n "$max_tokens" \
            '{model:$m,messages:[{role:"user",content:[
                {type:"text",text:$t},
                {type:"image_url",image_url:{url:("data:image/png;base64," + $b)}}
            ]}],max_tokens:$n,temperature:0}')"
}

e2e_api_rerank() {
    local model="${1:-$RERANK_MODEL}"
    curl -sf --max-time "${E2E_RERANK_TIMEOUT:-90}" -X POST "${LF_HOST}/v1/rerank" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc \
            --arg m "$model" --arg q "$E2E_RERANK_QUERY" \
            --argjson docs "$(e2e_rerank_documents_json)" \
            '{model:$m,query:$q,documents:$docs,top_n:3}')"
}

# TC-E11 discrimination request: documents = [irrelevant, relevant].
e2e_api_rerank_pair() {
    local model="${1:-$RERANK_MODEL}"
    e2e_api_rerank_docs "$model" "$E2E_RERANK_DISC_QUERY" \
        "$(jq -nc --arg i "$E2E_RERANK_DISC_IRRELEVANT" --arg r "$E2E_RERANK_DISC_RELEVANT" '[$i,$r]')"
}

# POST /v1/rerank without -f: prints "<http_code> <body>" so callers can
# assert on 4xx/5xx bodies (a refused headless GGUF answers 422).
e2e_api_rerank_docs() {
    local model="$1" query="$2" docs="$3" body code
    body="$(mktemp)"
    code=$(curl -s -o "$body" -w "%{http_code}" --max-time "${E2E_RERANK_TIMEOUT:-180}" \
        -X POST "${LF_HOST}/v1/rerank" -H "Content-Type: application/json" \
        -d "$(jq -nc --arg m "$model" --arg q "$query" --argjson docs "$docs" \
            '{model:$m,query:$q,documents:$docs}')" 2>/dev/null)
    printf '%s %s' "${code:-000}" "$(cat "$body")"
    rm -f "$body"
}

# Rerankers TC-E11 covers on the active engine: RERANK_MODEL plus one per
# remaining family (E2E_RERANK_EXTRA_*), or with E2E_RERANK_ALL=1 every
# reranker shortcut in that engine's catalog.
e2e_rerank_models_for_engine() {
    local engine="$1" fmt extra
    case "$engine" in
        omlx)     fmt=mlx;  extra="$E2E_RERANK_EXTRA_OMLX" ;;
        llamacpp) fmt=gguf; extra="$E2E_RERANK_EXTRA_LLAMACPP" ;;
        *)        fmt="";   extra="" ;;
    esac
    if [[ "${E2E_RERANK_ALL:-0}" -eq 1 && -n "$fmt" && -f "${E2E_REPO_ROOT:-.}/data/catalogs/$fmt.json" ]]; then
        jq -r 'keys[] | select(startswith("_") | not) | select(test("rerank"))' \
            "${E2E_REPO_ROOT:-.}/data/catalogs/$fmt.json"
        return
    fi
    printf '%s\n' "$RERANK_MODEL" $extra | awk 'NF && !seen[$0]++'
}

e2e_api_mtp_warm() {
    local model="${1:-$MTP_MODEL}" max_tokens="${2:-${E2E_MTP_MAX_TOKENS:-256}}"
    LMFORGE_SPECULATIVE_MODE=auto \
    curl -sf --max-time "${E2E_CHAT_TIMEOUT:-180}" -X POST "${LF_HOST}/v1/chat/completions" \
        -H "Content-Type: application/json" \
        -d "$(jq -nc \
            --arg m "$model" --arg t "$E2E_MTP_WARM" --argjson n "$max_tokens" \
            '{model:$m,messages:[{role:"user",content:$t}],max_tokens:$n,temperature:0,think:false,chat_template_kwargs:{enable_thinking:false}}')" \
        2>&1
}

e2e_mtp_status() {
    local model="${1:-$MTP_MODEL}"
    e2e_lf_status | jq -r --arg m "$model" \
        '.running_models[]? | select(.model_id == $m) | "\(.spec_mode // "off") \(.spec_stats.samples // 0)"' \
        2>/dev/null | head -1
}

e2e_http_post_code() {
    local path="$1" body="$2"
    curl -s -o /dev/null -w "%{http_code}" -X POST "${LF_HOST}${path}" \
        -H "Content-Type: application/json" -d "$body"
}

# ── Failure diagnostics ──────────────────────────────────────────────────────
# Re-issue a request WITHOUT curl -f so the error body is visible. The normal
# API helpers use -f, which discards the body on HTTP 4xx/5xx — that is why a
# failed embed/chat surfaced as an empty string. Use only on the failure path.
e2e_api_post_diag() {
    local path="$1" payload="$2" body code
    body="$(mktemp)"
    code=$(curl -s -o "$body" -w "%{http_code}" --max-time "${E2E_DIAG_TIMEOUT:-30}" \
        -X POST "${LF_HOST}${path}" -H "Content-Type: application/json" \
        -d "$payload" 2>/dev/null)
    printf 'HTTP %s — %s' "$code" "$(tr -d '\r' < "$body" | tr '\n' ' ' | cut -c1-300)"
    rm -f "$body"
}

e2e_embed_diag() {
    e2e_api_post_diag "/v1/embeddings" \
        "$(jq -nc --arg m "${1:-$EMBED_MODEL}" --arg t "${2:-probe}" '{model:$m,input:$t}')"
}

e2e_chat_diag() {
    e2e_api_post_diag "/v1/chat/completions" \
        "$(jq -nc --arg m "${1:-$CHAT_MODEL}" --arg t "${2:-probe}" \
            '{model:$m,messages:[{role:"user",content:$t}],stream:false,max_tokens:16}')"
}

e2e_vlm_remote_diag() {
    e2e_api_post_diag "/v1/chat/completions" \
        "$(jq -nc --arg m "${1:-$VLM_MODEL}" --arg u "${2:-$E2E_VLM_IMAGE_URL}" --arg t "$E2E_VLM_REMOTE_PROMPT" \
            '{model:$m,messages:[{role:"user",content:[{type:"text",text:$t},{type:"image_url",image_url:{url:$u}}]}],max_tokens:16,temperature:0}')"
}

e2e_vlm_base64_diag() {
    e2e_api_post_diag "/v1/chat/completions" \
        "$(jq -nc --arg m "${1:-$VLM_MODEL}" --arg b "${2:-$E2E_RED_PNG_B64}" --arg t "$E2E_VLM_BASE64_PROMPT" \
            '{model:$m,messages:[{role:"user",content:[{type:"text",text:$t},{type:"image_url",image_url:{url:("data:image/png;base64," + $b)}}]}],max_tokens:16,temperature:0}')"
}

e2e_rerank_diag() {
    e2e_api_post_diag "/v1/rerank" \
        "$(jq -nc --arg m "${1:-$RERANK_MODEL}" --arg q "$E2E_RERANK_QUERY" \
            --argjson docs "$(e2e_rerank_documents_json)" \
            '{model:$m,query:$q,documents:$docs,top_n:3}')"
}

# Classify a diag string ("HTTP <code> — …"): a 5xx means the engine accepted the
# request and crashed (a real defect — must FAIL, not hide as an unsupported
# capability); anything else (4xx/000/timeout) is treated as a genuine
# capability gap and SKIPs. Echoes "fail" or "skip".
e2e_diag_class() {
    local code="${1#HTTP }"; code="${code%% *}"
    [[ "$code" =~ ^5[0-9][0-9]$ ]] && echo fail || echo skip
}

# ── assertions (return 0 ok / 1 fail; set E2E_ASSERT_MSG) ───────────────────

e2e_assert_embed_response() {
    local resp="$1" label="${2:-embed}"
    local dims
    dims=$(echo "$resp" | jq -r '.data[0].embedding | length' 2>/dev/null) || {
        E2E_ASSERT_MSG="${label}: invalid JSON — ${resp:0:200}"
        return 1
    }
    if [[ "$dims" =~ ^[0-9]+$ ]] && [[ "$dims" -gt 0 ]]; then
        return 0
    fi
    E2E_ASSERT_MSG="${label}: empty embedding (dims=${dims})"
    return 1
}

# True for a long answer made of one or two characters (`GGGG…`), which a broken
# model gives with HTTP 200.
e2e_is_garbage() {
    local text distinct
    text=$(tr -d '[:space:]' <<<"$1")
    [[ ${#text} -ge 12 ]] || return 1
    distinct=$(grep -o . <<<"$text" | sort -u | wc -l)
    [[ "$distinct" -le 2 ]]
}

e2e_assert_chat_response() {
    local resp="$1" label="${2:-chat}" min_len="${3:-1}"
    local content
    content=$(echo "$resp" | jq -r '(.choices[0].message.content // "") + (.choices[0].message.reasoning_content // "")' 2>/dev/null) \
        || { E2E_ASSERT_MSG="${label}: invalid JSON — ${resp:0:200}"; return 1; }
    if e2e_is_garbage "$content"; then
        E2E_ASSERT_MSG="${label}: garbage instead of an answer — ${content:0:60}"
        return 1
    fi
    if [[ -n "$content" && ${#content} -ge $min_len ]]; then
        return 0
    fi
    E2E_ASSERT_MSG="${label}: empty or short content"
    return 1
}

e2e_assert_rerank_response() {
    local resp="$1" label="${2:-rerank}"
    local count
    count=$(echo "$resp" | jq -r '.results | length' 2>/dev/null || echo 0)
    if [[ "$count" -lt 1 ]]; then
        E2E_ASSERT_MSG="${label}: no results — ${resp:0:200}"
        return 1
    fi
    if ! echo "$resp" | jq -e '.score_type == "probability"
            and all(.results[]; .relevance_score >= 0 and .relevance_score <= 1)' >/dev/null 2>&1; then
        E2E_ASSERT_MSG="${label}: scores not probabilities in [0,1] — ${resp:0:200}"
        return 1
    fi
    return 0
}

# TC-E11: "<http_code> <body>" from e2e_api_rerank_pair must be a 200 whose
# relevant document (index 1) is a probability > 0.5 and beats the irrelevant
# one (index 0) by E2E_RERANK_MIN_MARGIN. Sets E2E_RERANK_DETAIL on success.
e2e_assert_rerank_discrimination() {
    local out="$1" label="${2:-rerank}" code resp rel irr
    code="${out%% *}"; resp="${out#* }"
    if [[ "$code" != "200" ]]; then
        E2E_ASSERT_MSG="${label}: HTTP ${code} — ${resp:0:300}"
        return 1
    fi
    if [[ "$(echo "$resp" | jq -r '.score_type' 2>/dev/null)" != "probability" ]]; then
        E2E_ASSERT_MSG="${label}: score_type is not \"probability\" — ${resp:0:200}"
        return 1
    fi
    rel=$(echo "$resp" | jq -r '.results[] | select(.index == 1) | .relevance_score' 2>/dev/null)
    irr=$(echo "$resp" | jq -r '.results[] | select(.index == 0) | .relevance_score' 2>/dev/null)
    if [[ -z "$rel" || -z "$irr" ]]; then
        E2E_ASSERT_MSG="${label}: missing scores — ${resp:0:200}"
        return 1
    fi
    if ! jq -ne --argjson r "$rel" --argjson i "$irr" --argjson m "$E2E_RERANK_MIN_MARGIN" \
            '$r >= 0 and $r <= 1 and $i >= 0 and $i <= 1 and $r > 0.5 and ($r - $i) >= $m' >/dev/null; then
        E2E_ASSERT_MSG="${label}: not discriminating — relevant=${rel} irrelevant=${irr} (need relevant>0.5, margin>=${E2E_RERANK_MIN_MARGIN})"
        return 1
    fi
    E2E_RERANK_DETAIL="relevant=$(printf '%.4f' "$rel") irrelevant=$(printf '%.4f' "$irr")"
    return 0
}

# Remove models flagged as pulled-by-test (associative via namerefs).
e2e_cleanup_pulled_models() {
    local bin="${LF_BIN:?}"
    local _model _flag
    for _pair in "$@"; do
        _flag="${_pair%%:*}"
        _model="${_pair#*:}"
        if [[ "${!_flag:-0}" -eq 1 ]]; then
            echo "  removing $_model (downloaded this run)"
            "$bin" models remove "$_model" 2>/dev/null || true
        fi
    done
}
