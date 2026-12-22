# LMForge — maintainer mental model

What a developer or agent joining today reads to understand the repository and its current state. User-facing
material lives in the [README](../../README.md); runtime diagrams live in
[ARCHITECTURE.md](../architecture/ARCHITECTURE.md). This file links to both and does not repeat them.

Sections 3–7 and 10 are added by the first change that touches each area.

## 1. Start here

LMForge is one Rust binary, `lmforge`, that is both a CLI and a daemon. The daemon probes the hardware, installs
and supervises the matching inference engine (llama.cpp variants on Linux/Windows, oMLX on Apple Silicon;
SGLang, vLLM and TabbyAPI are opt-in), and puts one OpenAI- and Ollama-compatible HTTP API in front of it on
port 11430. Every client talks to the daemon over that HTTP API, including the desktop UI and `lmforge run`.
The exceptions are CLI commands that act on local state directly: `init`, `pull` and `models list|scan` read or
write the data dir and model index without the daemon (`models unload` does go through the API).

**Reading order**

1. [README](../../README.md): what users install, call and configure.
2. [ARCHITECTURE.md](../architecture/ARCHITECTURE.md): system, request-lifecycle and model-lifecycle diagrams.
3. [ADR-006](../architecture/ADR-006-engine-residency.md) and [ADR-008](../architecture/ADR-008-pool-residency.md):
   how engines are kept resident, the idea most of `src/engine` is built around.
4. [DEV_GUIDE.md](./DEV_GUIDE.md): dev scripts, E2E tiers, environment variables.
5. §2 below for the repository layout.

**Run from source in five minutes**, isolated from any installed daemon: own config file, data dir and API port
(the engine base port follows the API port + 1). The config path must be isolated too; see §9. Engine binaries
install under the data dir, except oMLX on macOS, which `init` installs through Homebrew machine-wide.

```bash
cargo build
export LMFORGE_CONFIG=/tmp/lmforge-dev/config.toml   # never touch ~/.lmforge/config.toml
./target/debug/lmforge --data-dir /tmp/lmforge-dev init
./target/debug/lmforge --data-dir /tmp/lmforge-dev start --foreground --port 11530
# second shell
./target/debug/lmforge --data-dir /tmp/lmforge-dev pull qwen3:8b:4bit
curl http://127.0.0.1:11530/v1/chat/completions -H 'Content-Type: application/json' \
  -d '{"model":"qwen3:8b:4bit","messages":[{"role":"user","content":"Hello"}]}'
```

**Where to look when something fails**

| Symptom | Look at |
|---|---|
| Daemon doesn't come up | `lmforge start --foreground` output; `<data_dir>/logs/daemon.out.log` / `daemon.err.log` (service stdout/stderr) |
| A model fails to load or the engine dies | `GET /lf/status` → `last_errors` ([ADR-003](../architecture/ADR-003-last-errors-surface.md)); `lmforge logs --engine --component <model>` → `logs/engine-<model>.stderr.log` |
| Wrong engine or variant selected | `lmforge doctor` (installed variants, active one, runtime hints) |
| 401 from a client | `trusted_networks` / `api_key` in `config.toml` ([README: auth model](../../README.md#auth-model-in-two-sentences)) |
| Daemon-side errors in general | `lmforge logs [-f]` → `logs/lmforge.log*` (daily rolling) |

## 2. System map

**Context.** The container-level view (HTTP surface, middleware chain, orchestration core, residency strategies)
is [ARCHITECTURE.md §1](../architecture/ARCHITECTURE.md#1-system-architecture).

```mermaid
flowchart LR
    subgraph Clients
        CLI["lmforge CLI<br/>(run, status, models unload…)"]
        UI["Desktop UI<br/>Tauri shell + SvelteKit SPA"]
        APPS["Consumers<br/>DocIntel · CodeForge · IDEs · SDKs"]
    end
    D["lmforge daemon<br/>:11430"]
    subgraph Engines["Engine child processes (dynamic ports from :11431)"]
        LS["llama-server<br/>one per loaded model"]
        OM["omlx serve<br/>one shared server"]
        OPT["SGLang · vLLM · TabbyAPI<br/>(opt-in)"]
    end
    HF[(Hugging Face Hub)]
    GH[(GitHub Releases)]
    R2[(Cloudflare R2)]

    CLI -- HTTP --> D
    UI -- "HTTP + SSE" --> D
    APPS -- "HTTP (OpenAI / Ollama API)" --> D
    D -- "spawn · supervise · HTTP proxy" --> Engines
    D -- "model weights" --> HF
    D -- "upstream llama.cpp builds" --> GH
    D -- "CUDA llama.cpp bundles" --> R2
```

**Who talks to whom**

| From → to | Protocol | Why this one |
|---|---|---|
| Clients → daemon | HTTP/JSON on `127.0.0.1:11430` by default; `bind_address` widens it | one stable API regardless of engine; auth = `trusted_networks` CIDRs or Bearer `api_key` (`src/server/auth.rs`) |
| Daemon → engines | HTTP to child processes on loopback ports (`base_engine_port` = API port + 1, `src/engine/process_pool.rs`) | engines keep their own servers; the daemon proxies and supervises instead of linking them |
| Daemon → UI (live state) | SSE `GET /lf/status/stream` in the browser; the Tauri shell polls and re-emits as `lf:status` events | push for state changes, poll only for liveness |
| Daemon → HF / GitHub / R2 | HTTPS downloads. Engine artifacts are sha256-verified against pins compiled into the binary (`data/engines/llamacpp/`); LFS weight files against the sha256 Hugging Face publishes (`src/model/downloader.rs`) | reproducible engine installs; a changed artifact must get a new name (§9) |

Rule of thumb: requests go client → daemon → engine over HTTP; state changes travel back by broadcast (SSE or
Tauri events); nothing else crosses a process boundary.

**Repository layout**

```
lmforge/
├── src/                     daemon + CLI crate (one binary)
│   ├── cli/                 subcommands: init, start, service, pull, run, doctor, logs, …
│   ├── config/              config.toml load/merge/save (global + project overlay, schema version)
│   ├── engine/              registry, installer, variants, residency (process_pool / shared_server), manager
│   │   └── adapters/        one adapter per engine
│   ├── hardware/            OS/GPU/VRAM probe and cached hardware state
│   ├── logging/             tracing setup, log rotation
│   ├── model/               catalog resolver, downloader, model index, GGUF inspection, rerank heads
│   │   └── catalog/
│   ├── server/              axum router, auth, OpenAI/Ollama/native handlers, proxy, metrics
│   │   └── thinking/        two-call thinking pipeline (ADR-007)
│   └── util/                networking, port-owner detection, subprocess helpers
├── data/                    compiled-in data: engines.toml, catalogs/, engines/llamacpp/ (manifest, SHA256SUMS), draft_pairs.toml
├── ui/                      desktop UI, built separately
│   ├── src/                 SvelteKit SPA (also served by the daemon at /ui)
│   └── src-tauri/           Tauri 2 shell: tray, polling, service commands (HTTP client only)
├── gpu_probe/               Swift GPU probe compiled by build.rs on macOS
├── scripts/                 install/uninstall (sh + ps1), lmforge.sh/ps1 dev menus
│   ├── llamacpp-cuda/       CUDA bundle build, publish to R2, manifest update
│   ├── lib/                 shared E2E helpers
│   └── util/                dev and E2E utilities
├── tests/                   Rust integration tests (*.rs), E2E shell/PowerShell drivers, benches
├── packaging/winget/        winget manifests
├── docs/                    architecture/ (ADRs), dev/, engineering/, releases/, archive/ (stale)
└── .github/workflows/       ci, e2e, release, build-llamacpp-cuda
```

## 8. Decisions index

| Decision | Record |
|---|---|
| Engines are tiered default / opt-in / experimental; only `default` is auto-selected | [ADR-001](../architecture/ADR-001-engine-tiers.md) |
| `/lf/engines` contract and the UI tier switcher | [ADR-002](../architecture/ADR-002-engines-endpoint.md) |
| Engine failures surface through `last_errors` / `stderr_tail` | [ADR-003](../architecture/ADR-003-last-errors-surface.md) |
| Linux NVIDIA uses LMForge-built CUDA tarballs with bundled runtime libs and `$ORIGIN` RUNPATH | [ADR-004](../architecture/ADR-004-cuda-variant-pipeline.md) |
| Speculative decoding is MTP-first | [ADR-005](../architecture/ADR-005-speculative-decoding.md) |
| Residency: SharedServer (oMLX) vs ProcessPool (llama.cpp) | [ADR-006](../architecture/ADR-006-engine-residency.md) |
| Thinking is a two-call budgeted pipeline | [ADR-007](../architecture/ADR-007-thinking-pipeline.md) |
| "Pool" is a residency strategy, not a subsystem | [ADR-008](../architecture/ADR-008-pool-residency.md) |
| Low-VRAM discrete GPU admission and offload | [ADR-009](../architecture/proposals/ADR-009-low-vram-discrete-admission.md) (proposed) |
| Versions are pinned and recorded; upgrades are separate changes | [versions.md](../versions.md) |

**Open decisions**

- CUDA bundle self-containment: allowed host libraries beyond `libcuda.so.1` (amendment to ADR-004).
- Linux user service starts at boot (systemd linger) on every install.
- Authorization tiers: inference vs management routes; browser `Origin`/`Host` checks.
- Desktop and browser UI connecting to remote daemons; where API keys are held.
- Separate admin key from inference key.
- Built-in TLS versus a documented reverse proxy or tailnet.

## 9. Gotchas and runbook

| Trap | Why | What to do |
|---|---|---|
| `lmforge --data-dir X init` rewrites the **real** `~/.lmforge/config.toml` | the bootstrap config path is fixed at `~/.lmforge/config.toml` regardless of `--data-dir` (`bootstrap_config_path` in `src/config/mod.rs`), and `init --data-dir` pins `data_dir` into it | isolate dev and test instances with `LMFORGE_CONFIG` or `--config` as well as `--data-dir` |
| A new Rust release turns `main` red with no code change | new clippy lints fire on code that used to pass; CI used to install the latest stable | the compiler is pinned in `rust-toolchain.toml`; upgrade it deliberately and fix new lints in the same change |
| `swiftc` ignores `MACOSX_DEPLOYMENT_TARGET` | it targets the build host's OS unless given `-target`, so the GPU probe silently required the build machine's macOS | `build.rs` derives `-target` from the variable (default 12.0, the probe's API floor); check with `vtool -show-build` |
| A Homebrew formula prompt aborts `lmforge init` on macOS | `brew install` runs with a closed stdin, and oMLX ≥ 0.8 asks whether to skip its custom kernels | answer reviewed prompts per engine with `brew_install_answer` in `data/engines.toml`; never answer blindly |
| Republishing an engine tarball under the same name breaks existing installs | sha256 pins are compiled into each released binary (`data/engines/llamacpp/variants-manifest.json`, `SHA256SUMS`) | publish fixed artifacts under a new name; never overwrite a published object |

## 11. Changelog

| Date | PR | Change |
|---|---|---|
| 2026-12-22 | PR-00b | oMLX ≥ 0.8 installs unattended again (`brew_install_answer = "y"` keeps the generic kernels) |
| 2026-12-22 | PR-00a | CI repaired: Rust pinned to 1.100.1, macOS jobs on `macos-15` with minimum macOS 14, GPU probe built with an explicit target |
| 2026-12-22 | PR-00 | Mental model created (§1, §2, §8, §9, §11); `docs/versions.md` records current pins |
