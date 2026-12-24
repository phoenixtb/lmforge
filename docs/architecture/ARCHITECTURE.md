# LMForge Architecture

This document describes the actual runtime architecture of LMForge derived from the
source tree (`src/cli`, `src/server`, `src/engine`, `src/hardware`, `src/model`,
`src/config`). The README diagram is a simplified mental model; the diagrams below
are the source of truth.

The same three diagrams are exported for use in external documentation
(e.g. the portfolio product page). Export commands are at the bottom.

---

## 1. System architecture

The daemon is a single Rust binary that hosts an `axum` HTTP server, an
`EngineManager` that supervises inference backends via a **residency strategy**
(ADR-006), and a `ModelIndex` over the on-disk model store. Clients of every
flavour speak HTTP to the daemon on `127.0.0.1:11430` — the daemon proxies
to the active engine (one shared oMLX server on macOS, or one `llama-server`
process per loaded model on Linux/Windows).

```mermaid
flowchart LR
    %% ── Clients ──
    subgraph Clients["Clients"]
        UI["LMForge Desktop UI<br/>(Tauri + SvelteKit)"]
        IDE["IDE plugins<br/>Continue · Copilot-compatible"]
        APP["Custom apps<br/>curl · Python · LangChain"]
        DOC["DocIntel<br/>(downstream service)"]
    end

    %% ── Daemon process ──
    subgraph Daemon["LMForge Daemon — single Rust process on 127.0.0.1:11430"]
        direction TB

        subgraph HTTP["HTTP surface (axum Router)"]
            V1["/v1/* — OpenAI-compatible<br/>chat · completions · embeddings · rerank · models"]
            API["/api/* — Ollama-compatible<br/>chat · generate · tags"]
            LF["/lf/* — Native<br/>status · hardware · sysinfo · model/* · logs · config"]
            HM["/health · /metrics<br/>(auth-bypass)"]
            UIMOUNT["/ui — embedded SvelteKit"]
        end

        subgraph MW["Middleware chain (tower layers, outer → inner)"]
            direction LR
            CORS["CORS"] --> BODY["DefaultBodyLimit<br/>32 MB default"]
            BODY --> AUTH["Auth<br/>route tier · key · networks<br/>Origin · Host"]
            AUTH --> CONC["Concurrency<br/>semaphore<br/>503 on overflow"]
            CONC --> MET["Metrics span<br/>(Prometheus)"]
        end

        subgraph Core["Orchestration core"]
            MGR["EngineManager<br/>slot table · ManagerCommand mpsc<br/>broadcast(status) → SSE + Tauri"]
            IDX["ModelIndex<br/>models.json<br/>capability cache"]
            KA["Keepalive tracker<br/>(skipped on oMLX — native LRU)"]
            HW["Hardware probe<br/>OS · arch · GPU · VRAM"]
            CAT["Catalog resolver<br/>family:size:quant → HF repo"]
            DL["Downloader<br/>HF + sha256 verify"]
            IPF["Image preflight<br/>URL → data: URL rewrite"]
            THK["Thinking workflow<br/>two-call budget orchestrator"]
        end
    end

    %% ── Engine backends (ADR-006 residency) ──
    subgraph Engines["Engine backends (proxied via reqwest)"]
        direction TB
        subgraph SharedServer["SharedServer — oMLX · macOS default"]
            OMLX["omlx serve<br/>one process · all models<br/>native in-process LRU"]
        end
        subgraph ProcessPool["ProcessPool — llama.cpp · Linux/Windows default"]
            LCP["llama-server<br/>one process per loaded model<br/>LMForge LRU + VRAM admission"]
        end
    end

    %% ── Storage ──
    subgraph Store["~/.lmforge"]
        CFG["config.toml"]
        MDLS["models/<br/>weights · mmproj · tokenizer"]
        MIDX["models.json"]
        LOGS["logs/<br/>daemon + per-model"]
        PIDS["engines/<br/>PID files"]
    end

    %% ── External ──
    HF[(HuggingFace Hub)]

    Clients --> HTTP
    HTTP --> MW
    MW --> Core
    MGR -- spawn / supervise --> Engines
    MGR <-- proxy (reqwest) --> Engines
    Core --- Store
    DL --> HF
    Engines -. inference .- Engines

    classDef daemon fill:#1a1b2e,stroke:#8b5cf6,color:#f0f0f3
    classDef engine fill:#10121a,stroke:#60a5fa,color:#f0f0f3
    classDef store fill:#0b0d14,stroke:#5c6370,color:#9ca3b0
    classDef client fill:#0b0d14,stroke:#a78bfa,color:#f0f0f3
    class UI,IDE,APP,DOC client
    class OMLX,LCP engine
    class CFG,MDLS,MIDX,LOGS,PIDS store
```

### Key invariants

- **Residency strategy is engine-specific (ADR-006).** oMLX uses **SharedServer**
  (one `omlx serve`, all models on one port; oMLX owns LRU). llama.cpp uses
  **ProcessPool** (one `llama-server` per loaded model, each on its own port;
  LMForge owns admission and LRU). See [ADR-008](./ADR-008-pool-residency.md).
- **SGLang is not first-class.** `tier = experimental`: never auto-selected
  (including Linux NVIDIA ≥ 8 GB). Reachable only via `--engine sglang` on
  Linux x86_64, sm_90–sm_103. Production defaults are oMLX (macOS) and
  llama.cpp (Linux/Windows).
- **No model is preloaded.** Cold-load (3–60 s) is paid on first request,
  unless the operator opted into `[orchestrator] auto_load = [...]` or a
  consumer explicitly warmed via `POST /lf/model/switch`.
- **Engine choice is hardware-driven, not user-configured.** `hardware::detect()`
  picks the adapter at daemon start; users get a single OpenAI API regardless
  of what's underneath.

---

## 2. Request lifecycle

What happens between an HTTP `POST /v1/chat/completions` and the bytes
streaming back. The same flow applies to embeddings and reranking with a
different terminal handler.

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant CORS as CORS layer
    participant BODY as Body limit
    participant AUTH as Auth layer
    participant CONC as Concurrency
    participant MET as Metrics
    participant H as Handler<br/>(openai::chat_completions)
    participant IPF as Image preflight
    participant M as EngineManager
    participant A as Engine adapter
    participant E as Engine subprocess
    participant P as Proxy (reqwest)

    C->>CORS: POST /v1/chat/completions
    CORS->>BODY: pass
    BODY->>AUTH: pass (≤ 32 MB)
    AUTH->>AUTH: allowed for the route's tier?<br/>known Origin and Host?
    alt unauthorized
        AUTH-->>C: 401 / 403 with a code
    else authorized
        AUTH->>CONC: pass
        CONC->>CONC: try_acquire semaphore permit
        alt no permit
            CONC-->>C: 503 concurrency_limit · Retry-After: 1
        else permit acquired
            CONC->>MET: pass
            MET->>H: span(endpoint, method)
            H->>IPF: rewrite remote image_url → data: URL
            opt vision request
                IPF-->>H: 400 image_fetch_failed<br/>or 413 image_too_large
            end
            H->>H: capability gate<br/>vision_not_supported?
            H->>M: ensure_model(id, keep_alive) via mpsc
            M->>M: slot exists?
            alt slot resident
                M-->>H: port = N
            else cold load
                M->>A: adapter.start(role, port=next_free)
                A->>E: spawn subprocess<br/>(MLX / SGLang / llama-server)
                A->>E: health-poll until ready
                A-->>M: ActiveEngine
                M-->>H: port = N
            end
            H->>P: stream request to 127.0.0.1:N
            P->>E: HTTP POST
            E-->>P: SSE / JSON
            P-->>H: normalised response<br/>(OpenAI-spec compliant)
            H-->>MET: status, duration
            MET-->>CONC: release permit
            CONC-->>C: 200 + body
        end
    end
```

### Engine routing notes

- The proxy normalises engine quirks (strip `null` `reasoning_content`,
  inject missing `logprobs:null`, etc.) so clients see strict OpenAI shape.
- The `thinking_budget` path is owned by the `server/thinking/` module
  (`prepare_request` → `ThinkingContext`, per-engine `ThinkingAdapter`) and the
  two-call orchestrator in `server/proxy.rs`: a reasoning phase capped to the
  budget, then an answer phase with `enable_thinking: false`. Empty/native-reasoning
  edge cases (plain-answer fallback, oMLX truncation-echo dedup) are handled there.
  See `docs/architecture/ADR-007-thinking-pipeline.md`.
- **Blank-reply caveat (reasoning models).** Reasoning tokens share the response's
  `max_tokens` budget. A *native-reasoning* model (`phi4:reasoning`,
  `qwen3:Nb:thinking` — those that ignore `enable_thinking`) can spend the whole
  budget thinking and emit no answer (`finish=length`, empty `content`). The
  two-call orchestrator cannot bound these models, so LMForge instead floors
  `max_tokens` to `NATIVE_REASONING_MIN_TOKENS` (4096) for them — the
  industry-standard headroom remedy (OpenAI reserves ≥25k; Anthropic enforces
  `max_tokens > budget_tokens`). A pathologically small explicit `max_tokens` on
  such a model can still truncate; this is an inherent property of reasoning models,
  not a recoverable error (no provider does a second call to recover it).
- Streaming responses (`stream: true`) hold the semaphore permit for the
  full duration of the stream — that's why `max_concurrent_requests` caps
  *active inference*, not "request rate".

---

## 3. Model lifecycle

How a catalog shortcut (`qwen3:8b:4bit`) becomes a running inference port.

```mermaid
stateDiagram-v2
    [*] --> Catalog: lmforge pull qwen3:8b:4bit

    Catalog: Catalog shortcut<br/>family:size:quant[:variant]
    Resolve: Resolver<br/>pick HF repo for active engine<br/>(MLX vs GGUF vs safetensors)
    Download: Downloader<br/>HF API · sha256 vs X-Linked-Etag<br/>resume-safe
    Indexed: Indexed (on disk)<br/>models.json · capability cache

    Catalog --> Resolve
    Resolve --> Download
    Download --> Indexed: corrupt files auto-deleted

    Indexed --> Loading: first request<br/>or POST /lf/model/switch
    Loading: Adapter.start(role, port=next_free)<br/>health-poll until /health = OK
    Loading --> Resident: ready (3–60 s)
    Resident: Resident<br/>port allocated · keepalive armed<br/>broadcasts state to SSE + Tauri

    Resident --> Resident: request → reset idle timer
    Resident --> Unloading: idle > keep_alive<br/>or POST /lf/model/unload<br/>or LRU eviction
    Unloading: Adapter.stop(ActiveEngine)<br/>SIGTERM → wait → SIGKILL
    Unloading --> Indexed

    Indexed --> [*]: DELETE /lf/model/delete/{name}
```

### Lifecycle notes

- **Memory budget** is accelerator-aware (`engine::manager::evict_for_memory`):
  discrete GPU / unified memory use live free VRAM (`hardware::vram::get_free_vram`);
  CPU-only hosts use safety-first admission control
  (`hardware::vram::cpu_residency_free`) — the **tighter** of (a) live `available`
  RAM minus an OS reserve, and (b) a hard total-RAM footprint cap minus the
  summed estimate of resident models. The manager evicts the LRU slot when a new
  load wouldn't fit. CPU-only must not budget on VRAM (0 there); and budgeting on
  *total* RAM alone over-committed and OOM'd the host. On memory-tight machines
  (8 GB-class) this returns less than a model's need, so models run **sequentially**
  (evict-then-load) rather than co-resident — `tests/multi_model_e2e.sh --no-burst`
  exercises that path (all capabilities checked, no parallel/co-resident probes).
- **Active-aware eviction + admission control** (uniform across GPU and CPU). Each
  slot carries an in-flight counter (`ActiveSlot.inflight`): the orchestrator bumps
  it when a model is ensured `for_request`, and the request path's
  `server::InflightGuard` decrements it on completion (including streaming-body
  drop / client disconnect, via `attach_inflight_guard`). Eviction (`lru_idle_model_id`),
  the `max_loaded_models` cap, and the keep-alive TTL sweep **only ever drop idle
  slots** (`inflight == 0`) — a model serving a request is never torn down. If a
  cold load can't fit after evicting every idle slot, it is **rejected** (`503`,
  `Insufficient memory…`) instead of OOM'ing the host or killing live work; the
  caller retries once a model goes idle.
- **Two residency strategies** (ADR-006). `ResidencyKind` is a first-class seam:
  - **`SharedServer` (oMLX default):** one lazily-started `omlx serve --model-dir <parent>`
    on `base_engine_port`. All models are served through the same port; the `model`
    field routes to the right weights. oMLX owns LRU/TTL/eviction natively.
    LMForge does NOT evict oMLX slots (keepalive tracker is exempt for `engine_id="omlx"`).
    Pull → discovery requires a server restart (oMLX scans `--model-dir` once at
    startup); `ensure_model` detects newly-pulled models and restarts automatically.
    Set `LMFORGE_OMLX_SHARED=0` to revert to `ProcessPool` for debugging.
  - **`ProcessPool` (llama.cpp and all other non-oMLX engines):** one OS process per
    loaded model, each on its own port. LMForge owns admission (VRAM budgeting,
    `evict_for_memory`), LRU TTL sweep, and crash reaping. This is the production
    path for Linux and Windows. Experimental engines (SGLang, vLLM, …) reuse the
    same strategy when explicitly installed.
  - Both strategies return a uniform `ModelHandle { port, inflight }` to the proxy layer —
    callers are unaware of which strategy is active.
- **`max_loaded_models = 0`** in config means unlimited — VRAM is the only
  cap. Setting it to a fixed N caps concurrent residency regardless of VRAM.
- **Slot keys are model ids**, not repos. Pulling the same repo under two
  shortcuts gives two slots.

---

## Exporting diagrams

GitHub renders these inline. For external use (portfolio site, slide decks,
README banners), export Diagram 1 to SVG.

### Option A — Mermaid Live Editor (no setup)

1. Copy the ```` ```mermaid ```` block above into <https://mermaid.live>.
2. **Actions → SVG** (or **PNG**). Save as `lmforge_arch.svg`.

### Option B — `mmdc` (CLI, requires Node)

```bash
# One-shot, no global install:
npx -p @mermaid-js/mermaid-cli mmdc \
  -i docs/architecture/ARCHITECTURE.md \
  -o docs/architecture/lmforge_arch.svg \
  -t dark \
  -b transparent
```

`mmdc` exports every fenced mermaid block; pass `-i` with `--pdfFit` and
`-o ...svg` to get a single SVG per diagram (`-2.svg`, `-3.svg` suffixed).

### Where the exported SVG lives

The portfolio site keeps a hand-tuned SVG at
`titas-portfolio/static/images/projects/lmforge/lmforge_arch.svg` so the
visual identity matches the rest of the product page. Re-export when this
document changes; the diagram-as-code is the source of truth.
