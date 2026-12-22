# ADR-003: `last_errors` / `stderr_tail` — failure-visibility contract

- **Status:** Accepted (2026-05-27); amended 2026-12 (health-phase typed errors, log path)
- **Follows:** [ADR-001 — Engine tier model](./ADR-001-engine-tiers.md), [ADR-002 — `/lf/engines` endpoint](./ADR-002-engines-endpoint.md)
- **Stakeholders:** core, UI, support

## Context

Through Phase 2 the daemon already wrote engine-subprocess stderr to
`~/.lmforge/logs/engine-<model_id>.stderr.log` via `logging::rotation`. That gave
us the data on disk but nothing in the API surfaced it. Failed-load UX was:

> First-token request hangs → 503 after timeout → user opens a terminal,
> runs `lmforge stop`, finds the log dir manually, `less` the right
> stderr file, decides what went wrong.

That breaks on three counts:

1. **The CLI user has no signal beyond the timeout HTTP code.** They
   don't know whether the engine died at `mmap`, in `flash-attn`, or
   talking to CUDA.
2. **Tauri UI users can't drop into a shell at all.** The desktop app
   is the whole interaction.
3. **DocIntel / external clients** querying `/lf/status` see
   `overall_status: "degraded"` with no machine-readable failure context,
   so an automated supervisor can't decide whether to retry or escalate.

Phase 2.3 added `EngineState.last_errors`. Phase 6 wires the UI consumer.
This ADR pins the contract between the two so future refactors don't
silently drop fields the UI depends on.

## Decision

The daemon exposes a **`last_errors: Map<model_id, ModelLoadError>`** map
on `GET /lf/status`. The map is **always present** (it may be `{}`).
Every successful load **clears** the entry for that `model_id`; every
failed load **replaces** it.

`ModelLoadError` carries an RFC3339 timestamp, a short human message, a coarse
`severity`, and an optional `stderr_tail` containing the last N lines of the
engine subprocess's stderr. The UI renders the message inline and the
`stderr_tail` behind a per-card toggle.

### `ModelLoadError` schema

```jsonc
{
  "at": "2026-05-27T16:26:13.737175765+00:00",   // RFC3339 UTC
  "message": "No .gguf file found in model directory: /home/u/.lmforge/models/qwen3:8b:4bit. Pull the model first with: lmforge pull qwen3:8b:4bit",
  "stderr_tail": "ERROR cuda kernel sm_120 missing\nFATAL aborting",
  "severity": "user_error"                        // user_error | transient | engine_bug
}
```

| Field | Type | Notes |
| --- | --- | --- |
| `at` | RFC3339 UTC string | When the failure was recorded. UI renders relative ("5m ago") + absolute on hover. |
| `message` | `string` | Single human-readable line describing the failure. **Never** an opaque error code. When the daemon can suggest a fix (e.g. "Pull the model first with: …"), the suggestion is appended. |
| `stderr_tail` | `string \| null` | Last bytes of `~/.lmforge/logs/engine-<model_id>.stderr.log`. `null` when the engine never spawned (pre-flight failures) or when no log file exists. |
| `severity` | `"user_error" \| "transient" \| "engine_bug"` | Set **explicitly at the failure site** (not by parsing `message`). `user_error` = adapter raised a typed `EngineLoadError` (weights not pulled, engine not installed) → UI keeps it visible + actionable. `transient` = engine spawned but failed/never passed its health check (runtime crash/timeout) → UI may auto-demote after a short window. A health-phase failure that is a typed `EngineLoadError` (an early exit the dynamic loader caused, `MissingSharedLibrary`) is `user_error` instead: retrying cannot fix it. `engine_bug` = any other spawn-phase failure (surfaced loudly). |

### Bounds and tuning knobs

Both bounds live in the daemon, **not** the UI:

| Limit | Default | Override | Source |
| --- | --- | --- | --- |
| Max simultaneous tracked failures | **8 models** | *(not user-tunable)* | `MAX_LAST_ERRORS` in `src/engine/manager.rs` |
| Entry retention (TTL) | **600 s** | `LMFORGE_LAST_ERROR_TTL_SECS` (`0` disables) | `DEFAULT_LAST_ERROR_TTL_SECS` in `src/engine/manager.rs` |
| `stderr_tail` line count | **32 lines** | `LMFORGE_STDERR_TAIL_LINES` | `DEFAULT_STDERR_TAIL_LINES` in `src/logging/rotation.rs` |
| `stderr_tail` byte cap | **8 KiB** | *(not user-tunable)* | `DEFAULT_STDERR_TAIL_MAX_BYTES` in `src/logging/rotation.rs` |

When the map grows beyond `MAX_LAST_ERRORS`, the oldest entry by `at` is
evicted (FIFO). The byte cap is applied **before** the line cap to ensure
a single malformed engine line cannot blow the snapshot size.

### Eviction / clearing rule

```text
on successful load of <model_id>:    last_errors.remove(<model_id>)
on failed     load of <model_id>:    last_errors.insert(<model_id>, ModelLoadError { ... })
on map.len() > MAX_LAST_ERRORS:      evict the entry with the smallest `at`
on heartbeat tick (every 2 s):       evict entries older than LMFORGE_LAST_ERROR_TTL_SECS
on `lmforge stop`:                   last_errors persists as long as the daemon process lives;
                                     on cold start it begins empty again.
```

Successful loads clear because keeping a stale failure next to a now-
working slot is **strictly worse** than silence. Users would interpret
the stale card as "still failing" and re-run diagnosis. The TTL sweep
bounds the opposite case: a one-off cold-load failure for a model the user
never retries no longer lingers for the whole daemon lifetime.

### Dismissal (client-side)

The daemon does **not** expose a dismiss endpoint. Because the snapshot is
re-pushed every 2 s, dismissal is a **UI concern**: the Overview banner
tracks dismissed occurrences keyed by `${model_id}@${at}` in `sessionStorage`.
Dismissing hides that specific occurrence; a **new** failure (new `at`)
re-appears automatically. This keeps the server contract stateless while
letting users clear noise. `severity` lets the UI auto-demote `transient`
failures to a compact pill after a short window without losing the data.

### Capture path (engine subprocess → `last_errors`)

```
engine subprocess
  └── writes stderr → daemon's logging::rotation writer
        └── ~/.lmforge/logs/engine-<model_id>.stderr.log  (rotated, capped)

EngineManager::load(model_id) fails with anyhow::Error
  └── caller picks severity at the failure site:
  │     spawn phase  → LoadErrorSeverity::for_spawn_failure(err)
  │                    (downcast to EngineLoadError ⇒ user_error, else engine_bug)
  │     health phase → LoadErrorSeverity::for_health_failure(err)
  │                    (downcast to EngineLoadError ⇒ user_error, else transient)
  └── EngineManager::record_load_failure(model_id, err, severity)
        ├── stderr_tail = read_stderr_tail(&logs_dir, model_id)
        │     reads last DEFAULT_STDERR_TAIL_LINES (env-overridable)
        │     within DEFAULT_STDERR_TAIL_MAX_BYTES bytes
        ├── entry = ModelLoadError { at: now(), message: err.to_string(), stderr_tail, severity }
        ├── state.last_errors.insert(model_id, entry)
        └── if len > MAX_LAST_ERRORS: evict oldest by `at`
```

`record_load_failure` is `infallible-by-design`: every I/O error inside
it is swallowed silently. Surfacing diagnostics must **never** be allowed
to fail the actual load path.

### Where the entry **does not** appear

- **Pre-pull failures** (e.g. catalog miss, network error during model
  download). These are returned synchronously to the `/v1/chat/completions`
  caller as HTTP 4xx/5xx and don't touch `last_errors`. The map is for
  *cold-load* failures specifically — once a model is on disk, the next
  failure to materialise the engine slot is what users want to see.
- **Crashes after a successful load.** Today these are surfaced via
  `running_models[<id>].status = "error"` and the engine metrics
  (`restart_count`). They do **not** get a `last_errors` entry. Adding
  that is a candidate for a future ADR; the runtime-failure log lives in
  Observability already.

## Consumer contracts

### CLI

`lmforge status` (when implemented in a follow-up) reads
`last_errors[*]` and prints a one-line summary per failed model. The
`message` field is rendered as-is; `stderr_tail` is **not** printed
unless the user adds `--verbose`.

### UI (Phase 6)

The Overview route mounts an **Engine Load Errors** panel iff
`Object.keys(last_errors).length > 0`. Per-entry rendering:

```
┌─ <model_id>                                        5m ago ─┐
│  No .gguf file found in model directory: …                  │
│  ▸ stderr tail (1.4 KB)                                     │
└──────────────────────────────────────────────────────────────┘
```

Clicking the toggle expands an inline `<pre>` with `white-space: pre`
and a 220 px scrollable max-height. The card itself is the
last-error per `model_id`, so the user can have at most
`MAX_LAST_ERRORS` cards visible.

Status updates arrive via the existing transport (Tauri `lf:status`
event on desktop, SSE `/lf/status/stream` in the browser). No new
transport is added.

### External (DocIntel, supervisors, CI)

`GET /lf/status` returns `last_errors` as a top-level field. Empty
object iff no recent failures. Supervisor agents should treat any non-
empty `last_errors` for the **active** model as an actionable signal;
non-active models with old entries are advisory only.

## Consequences

### Positive

- **Cold-load failures stop being silent.** Both CLI and UI users see
  exactly what the engine said, without needing to know where logs live.
- **Single transport.** Piggy-backing on `/lf/status` means SSE clients,
  Tauri IPC consumers, and HTTP pollers all receive the same data with
  zero new wiring.
- **Bounded memory.** 8 entries × 8 KiB ≈ 64 KiB worst case on the
  daemon side; trivial. The status snapshot stays under ~100 KiB even
  in worst case.
- **Self-clearing.** Map entries vanish when their model loads
  successfully, and otherwise expire via the TTL sweep. The UI adds
  occurrence-keyed dismissal on top for immediate noise control.

### Negative / costs

- **`stderr_tail: null` is ambiguous.** Could mean "engine never spawned"
  *or* "log file missing". The UI documents this by suppressing the
  toggle entirely when `stderr_tail` is null; we accept the small
  ambiguity rather than fingerprinting the cause.
- **No crash-after-load entries.** A model that loads then dies mid-
  request shows up in `running_models[*].status` and metrics, but not
  here. That's a deliberate scope choice (see "Where the entry does not
  appear"); a follow-up ADR would extend the contract if needed.
- **Stderr language is whatever the upstream engine prints.** vLLM
  python tracebacks, SGLang multi-line CUDA errors, and `llama-server`
  one-liners all coexist in the same field. The UI renders them as
  `monospace pre`, accepting the heterogeneity.

### Neutral

- **The byte cap is not configurable.** 8 KiB is enough for every
  engine error we've observed in practice. Bumping it would require a
  code change + a recompile, which we consider a feature: it prevents
  ad-hoc operators from blowing up the snapshot size by accident.

## Test / regression posture

- **Unit tests** in `src/logging/rotation.rs` cover empty / missing /
  multi-line stderr files (`read_stderr_tail_*`).
- **Shape-regression guard** in `scripts/util/dev_test.sh` (Phase 1
  step 2): asserts `.last_errors | type == "object"` is present on
  every successful `/lf/status` fetch.
- **Live smoke** (validated during Phase 6):
  - `curl POST /v1/chat/completions` with a non-existent model name
    returns HTTP 503.
  - `curl /lf/status | jq .last_errors` shows the new entry
    immediately (cold-load path).
  - Re-running with a real model clears the previous entry on success.

## Future work

- **Crash-after-load entries.** Promote runtime crashes from
  `restart_count` only into a sibling `runtime_errors` map keyed by
  `model_id`. New ADR if/when needed.
- **Severity classification.** ~~Adding a coarse `severity` field~~ —
  **shipped.** `severity` (`user_error | transient | engine_bug`) is set
  explicitly at the failure site: adapters raise a typed
  `engine::adapter::EngineLoadError` for user-actionable cases (weights not
  pulled, engine not installed), the manager classifies spawn-phase failures
  by downcasting that error and tags health-phase failures `transient`. No
  message-text parsing on the daemon side.
- **Health-phase typed errors (amendment).** An engine that exits before its
  health check is classified once, at the failure site
  (`process_pool::early_exit_error`): exit 127 plus the loader's
  `error while loading shared libraries: <lib>` line in the stderr tail
  becomes `EngineLoadError::MissingSharedLibrary` with the distro package to
  install (`engine::shared_libs`), so `for_health_failure` reports
  `user_error`. The exit-code gate matters because the stderr log is appended
  across spawns: a loader line alone may belong to an earlier run. Every other
  early exit stays `transient` and its message gains the last stderr line. A
  typed health-phase error also skips the speculative-decoding retry (ADR-005)
  and never records a broken draft pair, since spec-dec did not cause it.
- **Streamed stderr.** Once Phase 7 lands a streaming-output subsystem,
  the UI could `follow` a failing model's stderr in real-time rather
  than reading the post-mortem tail. Until then, the post-mortem is
  strictly better than the previous nothing.

## References

- `src/engine/manager.rs` — `ModelLoadError`, `LoadErrorSeverity`,
  `MAX_LAST_ERRORS`, `DEFAULT_LAST_ERROR_TTL_SECS`, `record_load_failure`.
- `src/engine/adapter.rs` — `EngineLoadError` (typed user-actionable
  failures raised by adapters' `start()` paths).
- `src/logging/rotation.rs` — `read_stderr_tail` + bounds.
- `src/server/native.rs::status` — `/lf/status` response builder.
- `ui/src/lib/api.ts` — `ModelLoadError`, `LfStatus.last_errors`,
  `normalizeStatus`.
- `ui/src/routes/+page.svelte` — Engine Load Errors panel.
