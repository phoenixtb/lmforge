# LMForge — maintainer mental model

What a developer or agent joining today reads to understand the repository and its current state. User-facing
material lives in the [README](../../README.md); runtime diagrams live in
[ARCHITECTURE.md](../architecture/ARCHITECTURE.md). This file links to both and does not repeat them.

Sections 5, 6 and 10 are added by the first change that touches each area.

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
| The dashboard keeps asking for a key | §4 "Use the dashboard from another machine" |
| 401 or 403 from a client | the `code` in the response, explained in [http-auth.md](../contracts/http-auth.md) |
| Daemon-side errors in general | `lmforge logs [-f]` → `logs/lmforge.log*` (daily rolling) |

## 2. System map

**Context.** The container-level view (HTTP surface, middleware chain, orchestration core, residency strategies)
is [ARCHITECTURE.md §1](../architecture/ARCHITECTURE.md#1-system-architecture).

```mermaid
flowchart LR
    subgraph Clients
        CLI["lmforge CLI<br/>(run, status, models unload…)"]
        UI["Desktop UI<br/>Tauri shell + SvelteKit SPA"]
        WEB["Dashboard at /ui<br/>same SPA in a browser, on any machine"]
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
    UI -- "HTTP" --> D
    WEB -- "HTTP + SSE" --> D
    APPS -- "HTTP (OpenAI / Ollama API)" --> D
    D -- "spawn · supervise · HTTP proxy" --> Engines
    D -- "model weights" --> HF
    D -- "upstream llama.cpp builds" --> GH
    D -- "CUDA llama.cpp bundles" --> R2
```

**Who talks to whom**

| From → to | Protocol | Why this one |
|---|---|---|
| Clients → daemon | HTTP/JSON on `127.0.0.1:11430` by default; `[tls]` adds `https` on 11443 for other machines, `bind_address` widens the plain port | one stable API regardless of engine; who may call what: §3 Security |
| Daemon → engines | HTTP to child processes on loopback ports (`base_engine_port` = API port + 1, `src/engine/process_pool.rs`) | engines keep their own servers; the daemon proxies and supervises instead of linking them |
| Daemon → UI (live state) | SSE `GET /lf/status/stream` in the browser, read with `fetch` so that it can carry the key; the Tauri shell polls and re-emits as `lf:status` events (`watch_status` in `ui/src-tauri/src/lib.rs`) | push for state changes, poll only for liveness |
| Daemon → HF / GitHub / R2 | HTTPS downloads. Engine artifacts are sha256-verified against pins compiled into the binary (`data/engines/llamacpp/`); LFS weight files against the sha256 Hugging Face sends with its redirect to the CDN, asked for in a request of its own (`published_sha256` in `src/model/downloader.rs`). All go through `src/util/fetch.rs`, which continues a broken download and limits the time without a byte, never the whole | reproducible engine installs; a changed artifact must get a new name (§9) |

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
│   └── util/                networking, downloads, port-owner detection, subprocess helpers
├── data/                    compiled-in data: engines.toml, catalogs/, engines/llamacpp/ (manifest, SHA256SUMS), draft_pairs.toml
├── ui/                      desktop UI and dashboard; the latter ends up inside the binary (feature `dashboard`)
│   ├── src/                 SvelteKit SPA; `build` → build/ for the desktop app, `build:web` → build-web/ for the daemon's /ui
│   ├── e2e/                 Playwright tests of /ui against real daemons, local and remote
│   └── src-tauri/           Tauri 2 shell: HTTP client for the page, status poll and tray, service commands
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

## 3. Cross-cutting mechanisms

### Configuration

One TOML file, found at a fixed place that does not depend on `data_dir` (`--config`, else `LMFORGE_CONFIG`, else
`~/.lmforge/config.toml`): `data_dir` is itself a setting, so the file must be readable before it is known. A missing
file or setting falls back to the built-in defaults. `load` applies the CLI flags on top of the file. Logging starts
after that, because the file says what to log and where.

| Who writes the file | What it writes |
|---|---|
| `lmforge init`, file missing | the template: only `schema_version` is active, every other setting is commented out, so defaults keep following the binary. `--data-dir` (with `--models-dir`, `--catalogs-dir`) activates those lines |
| `lmforge init --data-dir`, file present and naming another directory | the line `data_dir`, after a warning |
| `POST /lf/config` and `POST /lf/storage/apply` (UI settings) | the lines of the settings that differ from what the daemon runs with. A setting that is removed is commented out, so its default applies again. Comments, order and what the user edited by hand since the start stay; a file that is not valid TOML is an error and stays as well |

The daemon reads the file once at start. The exception is `[speculative]`, which the llama.cpp adapter re-reads from
the same path on each model load. A models folder or memory limit saved over the API therefore waits for a restart:
`AppState` keeps the values of the start, and `restart_required` in the answers of `/lf/config` says that they differ from
the saved ones. A new setting that the UI offers and that is read at the start only belongs in `restart_required()`.

| File | Role |
|---|---|
| `src/config/default_config.toml` | the template; `#key = value` is a setting, `# text` is prose |
| `src/config/edit.rs` | `apply`, `set`: change settings in the text of the file |
| `src/config/global.rs` | `load`, `save` (atomic), `write_default_if_absent` (never overwrites); both write the file readable by its owner only |
| `src/server/native.rs` | `config_get`, `config_update`, `restart_required` |
| `ui/src/lib/memory.ts`, `ui/src/lib/components/MemoryLimits.svelte` | Settings → Memory: the limits, what they leave for other programs, when they cannot work (engine other than llama.cpp, or older than v0.3.1), and the restart. `gpuUse` splits the GPU memory on the Overview into models, other programs and free |
| `src/config/mod.rs` | `LmForgeConfig`, defaults, `bootstrap_config_path`, `load` precedence |
| `src/cli/init.rs` | `ensure_config_file` |
| `src/engine/adapters/llamacpp.rs` | `load_speculative_config` |

Unknown settings are ignored, so a file from another version always loads. A setting that is removed goes into
`REMOVED_SETTINGS` (`src/config/mod.rs`) with what to do instead; `lmforge start` names each one it finds.

### Security

The idea to own: a trusted address is not a trusted caller. A web page runs on a trusted machine, and a LAN device that
may run models should not reconfigure the daemon. So a request is judged on four things: the route's tier, the
client's network or key, the page it came from (`Origin`) and the name it used (`Host`). Rules and codes:
[http-auth.md](../contracts/http-auth.md); reasons: [ADR-011](../architecture/ADR-011-api-authorization-tiers.md).

A key has a role ([ADR-014](../architecture/ADR-014-scoped-api-keys.md)). `api_key` is the admin key until `admin_key` is
set; after that it opens the inference tier only and counts as no key elsewhere.

```mermaid
flowchart LR
    R[request] --> T{tier}
    T -- public --> OK[handler]
    T -- other --> O{Origin absent or known?}
    O -- no --> E1[403 origin_not_allowed]
    O -- yes --> L{loopback tier<br/>from elsewhere?}
    L -- yes --> E2[403 loopback_only]
    L -- no --> K{key opens the tier?}
    K -- yes --> OK
    K -- no --> N{networks allow the tier?}
    N -- no --> E3[401]
    N -- yes --> H{Host known?}
    H -- no --> E4[403 host_not_allowed]
    H -- yes --> OK
```

When the request carried the API key, the last two refusals become 403 `admin_key_required`.

The address is that of the connection, unless a header shows that a proxy passed the request on (`came_through_a_proxy`).
Then it is unknown: not loopback, and in no network but `0.0.0.0/0`. Not every proxy adds such a header; see §9.

| File | Role |
|---|---|
| `src/server/mod.rs` | `api_routes`: every route with its tier; `cors_layer` |
| `src/server/auth.rs` | `Keys` (which key opens what), `AuthPolicy::check`, `RouteTiers`, `Denial` (status, code, message) |
| `src/server/origin.rs` | which `Origin` and `Host` values are accepted |
| `src/server/discovery.rs` | announces the https port on the network ([ADR-017](../architecture/ADR-017-find-engines.md)) |
| `src/server/tls.rs`, `src/cli/tls.rs` | certificate, https listener; `lmforge tls` |
| `src/server/native.rs` | `config_get` hides the keys; `keep_file_only_settings` protects the settings above |

The middleware is added with `Router::layer`, which runs it after routing; that is how it knows the matched route.

**https** ([ADR-016](../architecture/ADR-016-built-in-https.md)). `[tls]` opens a second listener with the same router, so every rule above
holds on both ports; the plain one can stay on loopback. `TlsListener` runs each handshake in a task of its own, because a client that
connects and says nothing would otherwise block all others. It hands the client's address on as the plain listener does
(`peer_as_socket_address`); without that every rule about networks would refuse. The certificate is the user's, or made here
once. Nobody vouches for the latter, so it is known by its SHA-256 fingerprint, which `lmforge tls` prints.

Commands that ask the daemon (`status`, `stop`, `run`, `models unload`, `models scan`) go through
`src/cli/daemon_client.rs`, which adds the key from the config file or the environment. They must not rely on loopback
being trusted: with `trusted_networks = []`, the rule behind a reverse proxy, it is not.

The dashboard's own protection has two halves ([ADR-012](../architecture/ADR-012-ui-remote-connections.md)). What the
page may load and run is a policy inside `index.html`, written by the build (`ui/vite.config.js`) because it contains
the hash of the page's inline script. What a page cannot say about itself, such as "do not put me in a frame", is a
header from the daemon (`protect_dashboard` in `src/server/mod.rs`).

## 4. Flows

### Install a llama.cpp engine and catch missing host libraries

**Trigger.** `lmforge init` on Linux, or `lmforge engine install llamacpp [--variant …]`. NVIDIA hosts above the
driver floor get an LMForge-built CUDA bundle from R2; others get upstream's portable `vulkan`/`cpu` build. The
CUDA bundle is self-contained apart from glibc, libstdc++, libgcc_s and the driver's `libcuda.so.1`
([ADR-004](../architecture/ADR-004-cuda-variant-pipeline.md)); upstream builds are not, so missing host libraries
are detected rather than prevented.

```mermaid
sequenceDiagram
    participant U as lmforge init / engine install
    participant I as engine::installer
    participant R2 as R2 CDN
    participant S as engine::shared_libs
    participant P as engine::process_pool
    participant E as llama-server
    U->>I: install_variant(cuda12) or portable build
    I->>I: VERSION tag + bundle_revision match manifest?
    alt current
        I-->>U: skip download
    else stale or absent
        I->>R2: GET <bundle id>/…tar.gz (sha256 pinned)
        I->>I: extract to engines/llamacpp/variants/<id>/
    end
    I->>S: missing_shared_libs(dir) (ldd)
    S-->>U: ⚠ library + distro package, if any
    Note over P,E: first request for a model
    P->>E: spawn (LD_LIBRARY_PATH=<variant>/lib)
    E-->>P: exit 127 + loader error on stderr
    P->>P: wait for stderr tee, read tail, early_exit_error
    P-->>U: 503 "shared library X is missing … Fix: sudo apt install …" (user_error)
```

1. `install_variant` skips the download only when the installed `VERSION` has the manifest's `llamacpp_tag` **and**
   `bundle_revision` (absent = 1). A rebuilt bundle (`b9861r2`) is therefore fetched once by existing installs.
2. After any llama.cpp install, `warn_missing_shared_libs` runs `ldd` on the `llama-*` executables and every
   `*.so*` in the engine dir and its `lib/`, with the bundled `lib/` on `LD_LIBRARY_PATH` as at spawn. The
   install still succeeds; the warning names the package.
3. Upstream's builds go to `engines/` itself: `vulkan` and `cpu` on Linux, every build on Windows. They have no
   `VERSION` file, so `variant_of_libraries` names them by their backend libraries (`ggml-cuda.dll`,
   `libggml-vulkan.so`). `select` answers which build runs, not which one the hardware deserves: `doctor`,
   `engine list`, the start check and the spawn all use it.
4. At load time an engine that exits before its health check is classified by `early_exit_error`: exit 127 plus
   the loader's `error while loading shared libraries` line becomes `EngineLoadError::MissingSharedLibrary`
   (`user_error`, no spec-off retry, no broken-pair record); any other exit carries the last stderr line
   (`transient`).

| File | Role |
|---|---|
| `src/engine/installer.rs` | `install_variant`, `current_install_tag`, `warn_missing_shared_libs` |
| `src/engine/variant.rs` | embedded `variants-manifest.json`, `bundle_revision`; `select`, `variant_of_libraries` |
| `src/engine/shared_libs.rs` | `ldd` scan, loader-line and `ldd` parsers, distro package hints |
| `src/engine/process_pool.rs` | `wait_slot_health`, `early_exit_error`, spec-off retry gate |
| `src/engine/manager.rs` | `LoadErrorSeverity::for_health_failure` |
| `src/cli/doctor.rs` | `shared_libs` line for the active engine dir |
| `scripts/llamacpp-cuda/build-variant.sh` | builds a bundle in Rocky 8, bundles `libgomp.so.1`, runs the gate |
| `scripts/llamacpp-cuda/check-bundle-deps.sh` | allowlist gate over every `NEEDED` entry (`readelf`) |
| `scripts/llamacpp-cuda/bundle-id.sh` | `<tag>` or `<tag>r<N>` from `variants.conf` |

| When things go wrong | Where it shows | Fix |
|---|---|---|
| Host lacks a library an upstream build needs | install warning; `lmforge doctor` → `shared_libs`; load error naming the package | install the named package |
| A new bundle needs a library outside the allowlist | `check-bundle-deps.sh` fails the build, naming object and library | bundle it in `build-variant.sh`, or extend the allowlist in an ADR-004 amendment |
| Rebuild published under an existing key | `publish-r2.sh` / workflow refuse | bump `bundle_revision` in `variants.conf` |
| `ldd` missing or wedged | doctor prints `not checked (…)`; installer logs a warning | none needed for loading; the check is advisory |

**Demo.** In a disposable `docker run --rm --gpus all ubuntu:26.04` container (no `libgomp1`): install, pull,
chat. Then delete `variants/cuda12/lib/libgomp.so.1` and run `lmforge doctor`, which lists
`libgomp.so.1 … fix: sudo apt install libgomp1`.

### Run the daemon as a service (Linux: start at boot)

**Trigger.** `scripts/install-core.sh` or `lmforge service install`. Every platform gets a per-user service (launchd
agent on macOS, HKCU Run key on Windows, systemd user unit on Linux). A systemd user unit runs only while the
user's service manager does, which without logind *linger* means only while the user is logged in; a headless
server would have no API after reboot. So the Linux install turns linger on when polkit allows it, and never uses
sudo ([ADR-010](../architecture/ADR-010-linux-service-starts-at-boot.md)).

```mermaid
sequenceDiagram
    participant I as service install
    participant S as systemctl --user
    participant L as loginctl / logind
    I->>S: write ~/.config/systemd/user/lmforge.service, daemon-reload, enable --now
    I->>L: show-user <uid> -p Linger --value
    alt yes
        I-->>I: "starts at boot"
    else no
        I->>L: enable-linger --no-ask-password <uid>
        alt polkit allows
            I-->>I: "starts at boot: enabled linger"
        else refused
            I-->>I: "starts at login; run: sudo loginctl enable-linger <user>"
        end
    else unreadable (no logind)
        I-->>I: "starts at login (loginctl unavailable)"
    end
    Note over L: at boot, logind starts user@<uid> for lingering users → lmforge.service
```

1. Linger state comes from `loginctl show-user`, or from logind's record `/var/lib/systemd/linger/<user>` when the
   user has no session; unreadable is reported as unknown, never as off.
2. `--no-ask-password` keeps `curl | bash` from hanging on a polkit prompt. Ubuntu 26.04's default polkit lets a
   user enable its own linger over SSH; stricter policies refuse, and the install prints the admin command.
3. `service status`, `lmforge doctor` and the installer's closing message all report the same state.
4. The service manager starts the daemon again after a crash only (`Restart=on-failure`; `KeepAlive.SuccessfulExit = false` on macOS), so
   `lmforge stop` and `POST /lf/shutdown` last. `lmforge start` starts the installed service, not a second kind of process, as long as the
   configuration is the default one that the service uses (`service_runs`). Units written by v0.3.2 and earlier restart always, until
   `service install` or an upgrade writes them anew.
5. The installers, `service status` and the desktop app ask the address of the configuration (`LmForgeConfig::local_url`) and accept only
   an answer that is LMForge's.
6. On SIGTERM the daemon gives running answers 3 seconds, stops its engines and exits (`serve` in `src/server/mod.rs`). The dashboard and
   the app hold a status stream that never ends, so waiting for all connections would last until the service manager kills the daemon.
7. Uninstall leaves linger on (a per-user flag other services may use) and prints `loginctl disable-linger`.

| File | Role |
|---|---|
| `src/cli/linger.rs` | state parsing, outcome decision, messages, `loginctl` calls |
| `src/cli/service.rs` | `install_systemd`, `service_status`, `uninstall_systemd`, `service_runs`, `daemon_answers`; `systemctl_user` tries twice, because systemd drops its connections when it updates itself |
| `src/cli/doctor.rs` | `print_service` block |
| `scripts/install-core.sh`, `scripts/uninstall-core.sh` | closing message, linger note on uninstall |

| When things go wrong | Where it shows | Fix |
|---|---|---|
| Headless host has no API after reboot | `lmforge service status` → `Linger : no (…)` | run the printed `sudo loginctl enable-linger <user>` |
| `Linger : unknown` | no logind (container, non-systemd init) | the user unit cannot start at boot there; use the host's init system |
| `systemctl --user` fails during install ("no user session bus") | install run without a login session (e.g. `sudo -u`) | run the installer in a real login or SSH session as that user |

**Demo.** As a fresh user over SSH: `lmforge service install` prints the linger outcome; `lmforge service status`
shows `Linger`. With linger on and no session, `loginctl list-sessions` shows only the `manager` session while the
daemon answers `/health`.

### Use the dashboard from another machine

**Trigger:** a browser opens `http://<daemon>:11430/ui`. The page talks to the daemon it came from. Looking needs no key
inside `trusted_networks`; changing something, and reading logs, does. The key lives in the page's memory, so a reload
forgets it ([ADR-012](../architecture/ADR-012-ui-remote-connections.md)).

```mermaid
sequenceDiagram
    actor U as User
    participant P as Page (request())
    participant K as Key dialog
    participant D as Daemon
    U->>P: Save setting
    P->>D: POST /lf/config
    D-->>P: 401 management_key_required
    P->>K: askForKey('manage')
    K->>D: GET /lf/config (which keys has it?)
    U->>K: types the key
    K->>D: GET /lf/logs/list with the key
    D-->>K: 200: accepted
    K-->>P: key set, reads that had failed run again
    P->>D: POST /lf/config with the key
    D-->>P: 200
```

1. `request()` adds the address and the key. When a key would help, it asks for one, but only if the user is waiting for
   the result, which is everything but GET unless the caller says otherwise. A read that runs by itself raises the banner.
2. Requests refused at the same time share one dialog. Each is repeated once, and a second time only when the API key
   opened the engine but the request needs the admin key.
3. The dialog checks a key before accepting it, on a read that needs the admin key. `admin_key_required` there means that
   it is the API key, which is enough to look and chat but not to manage.
4. The status stream reconnects after 1 to 30 s, and after 45 s of silence (the daemon pings every 15 s). After a 401 it
   waits for a key.
5. Pages reload only what had failed. Loading everything again would overwrite a setting that is being saved.

| File | Role |
|---|---|
| `ui/src/lib/connection.ts` | address of the daemon; `isDesktop()` |
| `ui/src/lib/auth.ts` | the key, the shared question for it, `onKeyEntered`, `keyNeeded` |
| `ui/src/lib/http.ts` | `request()`, `ApiError` with the daemon's explanation, key check |
| `ui/src/lib/sse.ts` | event parser, reconnecting `follow()` |
| `ui/src/lib/components/KeyDialog.svelte`, `KeyBanner.svelte` | asking for the key |
| `ui/src/routes/+layout.svelte` | mounts both; health poll and status stream in the browser |

| When things go wrong | Cause | Fix |
|---|---|---|
| "has no API key" in the dialog | the daemon has no key at all, so nobody can manage it from elsewhere | set `api_key` in its `config.toml`, restart it |
| "This is the API key" in the dialog | the daemon has an admin key, and this needs it | enter `admin_key` |
| Banner on every page | the browser's address is outside `trusted_networks`, or a proxy is in between | enter the key; without a proxy, adding the network works too |
| "Forbidden" for everything without a key | the daemon does not know the host name in the address bar | use its IP address, or add the name to `allowed_hosts` |
| Something works on `localhost` only | the code uses an API that browsers keep for secure pages | see §9 |

**Demo.** Start a daemon with `LMFORGE_API_KEY=demo` and `bind_address = "0.0.0.0"`, open `/ui` from another machine, and
save a setting. On one machine: `npm run test:e2e` in `ui/`, which gives the daemon a second host name.

### Ask the daemon from the desktop app

**Trigger:** any request of a page that runs in the desktop app. The page never opens a connection to the daemon itself;
the app's Rust side does, so that keys stay out of the page
([ADR-012](../architecture/ADR-012-ui-remote-connections.md)).

```mermaid
sequenceDiagram
    participant P as Page (request())
    participant T as desktop.ts
    participant R as EngineClient (Rust)
    participant D as Daemon
    P->>T: engineFetch(path, init)
    T->>R: engine_request(engine, path, …) with a channel
    R->>D: address + path, Bearer key
    D-->>R: status, headers
    R-->>T: status, headers
    T-->>P: Response whose body is a stream
    loop as it arrives
        D-->>R: part of the body
        R-->>T: channel: raw bytes
    end
    R-->>T: channel: {"error": null} or the reason
```

1. `send()` in `http.ts` is the only place that chooses between `fetch` and `engineFetch`. Everything above it, the key
   dialog included, is the same in the browser and in the app.
2. A request is known by the id of its channel. Aborting it, or cancelling its body, sends `cancel_request`, which closes
   the connection; the daemon stops generating.
3. When the page loads again, all its requests are cancelled. Without that, a followed log would stay open for good.
4. A connection that breaks ends the body with an error, not with a normal end.
5. `watch_status` looks at `/health` and `/lf/status` every 2 s, with the key in use, and shows the
   result in the page and in the tray. Three failures in a row mean offline.

| File | Role |
|---|---|
| `ui/src/lib/desktop.ts` | the page's half: a `fetch` made of a command and a channel |
| `ui/src-tauri/src/engine_client.rs` | the app's half: address, key, timeouts, cancelling |
| `ui/src-tauri/src/lib.rs` | commands, `watch_status`, start and stop of the local daemon |
| `ui/src-tauri/src/tray.rs` | icon and tooltip for what the last look found |

| When things go wrong | Cause | Fix |
|---|---|---|
| Tray says "Access refused" | the daemon runs, but gives its status only with a key | enter the key in the app |
| "error sending request … : …" in the page | the daemon cannot be reached; the last part names the reason | `lmforge status` on that machine |
| A request ends after 15 minutes of silence | read timeout of the app | look for the request in `lmforge logs`; the longest silence in normal work is the load of a large model |

**Demo.** `npm run tauri dev` in `ui/` with a daemon on this machine; stop a chat halfway and watch `lmforge logs -f`.

### Use a daemon on another machine from the desktop app

**Trigger:** the user picks another engine in the sidebar, or adds one on the page "Engines" (`/connections`). The app has
one daemon in use at a time; `connections.json` holds the list, the operating system's key store the keys.

```mermaid
sequenceDiagram
    actor U as User
    participant P as Page
    participant C as connection_commands.rs
    participant S as Key store
    participant E as EngineClient
    U->>P: picks "gpu box"
    P->>C: use_connection(address)
    C->>C: connections.json: in use
    C->>S: key for this address?
    S-->>C: key, or none
    C->>E: connect(address, key)
    C-->>P: done
    P->>P: loads again at /
    P->>C: connections
    C-->>P: list, the one in use, has_key
    P->>E: requests, each naming the address it was loaded for
```

1. A connection is known by its normalized address, and a key belongs to an address. Editing the address therefore
   deletes the key; the form asks for it again.
2. A request that names another address than the one in use is refused in Rust. A page that is about to be replaced
   cannot reach the new daemon.
3. "Test connection" (`probe.rs`) asks `/health` without the key first. Something that is not LMForge never gets the key.
   A refused certificate and a proxy without its engine are results of their own, because their fixes are elsewhere.
   For a refused certificate the probe reads the fingerprint in a second handshake that it ends itself (`fingerprint_at`). After
   the user compared it, it is kept in `connections.json`, and the client for this engine accepts that certificate only,
   whatever name or address is in it. Each `Target` therefore has an HTTP client of its own.
   "Find engines on this network" (`discovery.rs`) only fills in the form. Anyone on the network can announce an engine, so only `https`
   ones are announced and listed: the comparison of the fingerprint comes before the key
   ([ADR-017](../architecture/ADR-017-find-engines.md)).
4. At start the key store is read on a thread of its own, because it may wait for the user to unlock it. Until then the
   page works without a key and shows the banner; the event `lf:key` makes it load again what was refused.
5. Starting, stopping, restarting and choosing folders is offered for `LOCAL_ENGINE` only, and `local_only` in `lib.rs`
   refuses it for any other address.
6. The page "Engines" works without a daemon: it is where a wrong address is corrected.
7. Each time the daemon comes online, `VersionBanner.svelte` compares its version with the app's. Major and minor count,
   and so does `min_ui_version` from `/health`; patch releases do not. It warns and blocks nothing. In a browser there is
   nothing to compare: the daemon serves the page.

| File | Role |
|---|---|
| `ui/src-tauri/src/connections.rs` | the list, `normalize`, `connections.json` |
| `ui/src-tauri/src/keys.rs` | `Store` (the system's key store), keys it did not take |
| `ui/src-tauri/src/certificate.rs` | accepts one certificate, by its fingerprint |
| `ui/src-tauri/src/discovery.rs` | searches the network for announced engines |
| `ui/src-tauri/src/probe.rs` | what an address and a key are good for |
| `ui/src-tauri/src/connection_commands.rs` | the commands; none returns a key |
| `ui/src/lib/connections.ts` | the page's half: switching, wording of test results |
| `ui/src/lib/version.ts` | when versions differ too much, and what to say then |
| `ui/src/routes/connections/+page.svelte`, `ui/src/lib/components/ConnectionSwitcher.svelte` | list and form; the engine button with its menu, above the status row of the sidebar and on the start screens |

| When things go wrong | Cause | Fix |
|---|---|---|
| "Nothing answers at this address" | the daemon listens on loopback only, or a firewall is in between | `[tls]` or `bind_address = "0.0.0.0"` in its `config.toml`, restart it; open port 11443 or 11430 |
| "does not trust its certificate" | the engine made it itself, or a proxy has its own certificate authority | compare the fingerprint with `lmforge tls`; for a proxy, install its `root.crt` ([REMOTE_ACCESS.md](./REMOTE_ACCESS.md)) and restart the app |
| "does not know this host name" | the daemon accepts only names it knows from clients without a key | its IP address, a key, or `allowed_hosts` |
| The key is asked for after every start | no key store (Linux without a Secret Service), or the user refused it | the message after typing the key gives the reason of the store |
| "The list of connections was damaged" on the page "Engines" | `connections.json` is damaged | it was kept as `connections.damaged-N.json`; add the engines again |

**Demo.** A daemon on another machine with `bind_address = "0.0.0.0"` and an `api_key`; add it with "Test connection", use it,
and open Observability: the logs need the key and load without a question.

## 5. Data and contracts

### Model folders

An installed model is a folder in `models_dir` and an entry in `<data_dir>/models.json`, which holds the path of the folder relative to
`models_dir`. No entry holds a file name: the engine and everything that reads a model (size, MTP, reranker head, KV geometry) ask
`GgufWeights::find`. It takes the largest model of the folder, the parts of a split one counted together, and looks into subfolders only when
the folder itself has none, because repos keep split files there. A folder must therefore hold one quantization.

| Folder | Holds |
|---|---|
| `<repo>-<quantization>`, e.g. `qwen3-0.6b-gguf-ud-q4_k_xl` | a GGUF pull; the quantization is read from the name of the chosen file, so two shortcuts that choose the same file share it |
| `<repo>` | MLX and safetensors, which have one quantization per repo; a GGUF file whose name has no known quantization; every GGUF pull up to v0.3.0 |
| `<repo>-<revision>` | a pull of `repo@revision` |

A model in an old folder stays there until `lmforge models scan` finds other quantizations next to it. Nothing else moves files, because
`models_dir` can be shared between machines, and the others need a scan afterwards.

| File | Role |
|---|---|
| `src/model/weights.rs` | `GgufWeights`: which file the engine opens, its parts and total size; `sort_as_loaded`, the same order for file names |
| `src/model/resolver.rs` | quantization of a file name, folder names, the catalog shortcut of a folder |
| `src/model/folders.rs` | `PullTarget`: folder and files of a pull, for the CLI and the daemon; `mixed` and `separate`: which files have to move, and moving them |
| `src/cli/models.rs` | the scan: asks the daemon what is loaded, separates, rebuilds the index; the notice of `start` and `doctor` |

Whoever removes or moves weights unloads first and waits for the answer (`manager::unload`): it comes when the engine process has ended. If it
does not come within 15 s, usually because the model is still loading, nothing is touched.

The weights are renamed before the index is saved, so an interruption leaves an entry whose file is in the sibling folder. The next scan
finds it there.

## 7. What proves what

| Claim | Proof |
|---|---|
| A CUDA bundle cannot ship with an unbundled, non-allowlisted dependency | `scripts/llamacpp-cuda/test-check-bundle-deps.sh` (CI lint job); `check-bundle-deps.sh` runs in every bundle build |
| Existing installs fetch a rebuilt bundle exactly once | `install_short_circuits_only_when_tag_and_revision_match` |
| One dropped connection between the thinking and answer requests does not fail a chat request, streaming or not | `non_streaming_call2_answers_after_one_dropped_connection`, `call2_transport_error_after_retry_still_emits_terminal_finish_reason` |
| Thinking never uses up the context the answer needs, whatever budget is asked for | `tests/thinking_budget_context.rs` |
| Slow thinking in a non-streaming chat ends after 90 s and is answered; an answer that has begun is not cut off | `thinking_that_runs_out_of_time_ends_like_an_exhausted_budget`, `an_answer_that_has_begun_is_not_cut_off_by_the_thinking_time_limit` |
| An engine killed by the loader reports the missing library and its package as `user_error` | `health_wait_reports_missing_library_when_engine_exits_127`, `early_exit_with_loader_error_is_a_typed_missing_library` |
| A loader line left in the appended log by an earlier run does not misclassify a later failure | `loader_line_from_an_earlier_run_does_not_classify_a_non_127_exit` |
| A missing library never triggers the spec-off retry or a broken-pair record | `spec_off_retry_only_for_an_untyped_early_crash_with_spec_on` |
| Other early exits carry the engine's last stderr line | `health_wait_reports_last_stderr_line_when_engine_exits_early` |
| The install-time and doctor scan finds libraries the loader cannot resolve | `scan_flags_a_library_the_loader_cannot_find` (Linux) |
| Load-failure responses stay valid JSON whatever stderr contains | `load_error_body_stays_valid_json_when_the_message_quotes_stderr` |
| `service install` says "starts at boot" only when linger is actually on, and otherwise prints the exact command | `install_message_says_boot_only_when_linger_is_on`, `refused_message_gives_the_exact_command` |
| Linger is enabled only when known to be off, and unknown is never reported as off | `linger_outcome_does_not_try_to_enable_when_already_on_or_unknown`, `linger_outcome_reports_whether_enabling_worked`, `parses_linger_value_output` |
| A memory limit counts loaded models by the memory they are in, evicts idle ones, and never adds memory | `loaded_models_count_against_the_limit_of_the_memory_they_are_in`, `an_idle_model_is_unloaded_to_stay_below_the_limit`, `a_limit_only_ever_lowers_what_is_free` |
| The size shown for a loaded model is what the load took from the GPU, unless that cannot be right | `a_measured_size_below_the_weights_on_the_gpu_is_not_believed`; `ui/e2e/dashboard.spec.ts`, "the overview tells what models and other programs take of the GPU memory" |
| A memory limit changed in the UI is reported as waiting for a restart until it is as before | `a_changed_memory_limit_waits_for_a_restart`; `ui/e2e/dashboard.spec.ts`, "a memory limit is saved, waits for a restart, and can be removed" |
| The engine keeps the GPU limit as well, whatever context the model was trained with | `a_limit_tells_the_engine_how_much_to_leave_free`, `a_draft_model_is_not_used_when_it_would_break_the_limit` |
| A limit that cannot be kept is refused, not ignored | `a_memory_limit_must_be_more_than_zero`, `a_memory_limit_of_zero_is_a_400_and_is_not_saved` |
| A config file with removed settings loads, and each one is named | `a_file_with_removed_settings_loads_and_each_one_is_named_once`, `a_project_file_is_named_but_not_read` |
| Admission works with the RAM the machine has now | `grown_ram_replaces_the_recorded_total_and_leaves_the_gpu_alone` |
| The reported llama.cpp build is the one that runs | `a_build_is_named_by_its_libraries`, `the_installed_portable_build_is_the_active_one`, `a_portable_build_counts_as_installed_under_its_own_name` |
| Removing one quantization does not delete the files of another | `removing_one_quantization_keeps_the_files_of_the_other`, `deleting_a_model_keeps_files_that_another_one_uses` |
| A split model is opened at its first part and counted with all of them | `a_split_model_in_a_subfolder_starts_with_its_first_part`, `a_split_model_is_compared_by_the_size_of_all_its_parts` (`weights.rs`) |
| A pull fetches one quantization, not others whose names contain it | `a_quantization_is_not_mixed_with_one_whose_name_contains_it` (`resolver.rs`) |
| A request right after boot waits for the GPU driver, and only then | `a_load_right_after_boot_waits_for_the_driver`, `a_gpu_that_never_answers_is_waited_for_only_after_boot` (`vram.rs`) |
| `keep_alive` 0 unloads after the request, a negative one never, and nonsense is refused | `zero_expires_right_after_the_request_and_forever_never_does`, `a_negative_value_keeps_the_model_loaded` (`keepalive.rs`), `an_unreadable_keep_alive_is_rejected_with_400` |
| Models without an index are found at start | `an_empty_index_is_filled_at_start_and_other_folders_are_left_out` (`src/cli/models.rs`) |
| Quantizations of a GGUF repo never share a folder, for every catalog shortcut | `quantizations_of_a_repo_never_share_a_folder` |
| Models pulled before that keep working without a download or a move | `a_model_in_the_old_folder_stays_there`, `an_installed_model_is_not_joined_by_a_file_that_the_repo_chooses_now` |
| Separating a folder loses nothing, also when it is interrupted, and leaves loaded models alone | `each_quantization_gets_its_own_folder_and_a_copy_of_the_projector`, `an_interrupted_separation_is_completed`, `a_failed_move_changes_nothing`, `scan_does_not_separate_what_the_daemon_has_loaded_or_may_have` |
| `models scan` gives a pulled model its shortcut back and does not guess | `scan_gives_a_pulled_model_its_shortcut_back`, `a_folder_that_two_shortcuts_fit_is_not_guessed` |
| `init` never changes an existing config unless `--data-dir` names another directory | `init_leaves_an_existing_config_byte_for_byte`, `leaves_an_existing_config_byte_for_byte`, `a_data_dir_is_stored_in_an_existing_config_without_losing_its_settings` |
| The config template lists every setting with its real default | `default_config_template_documents_every_setting_with_its_default`, `default_config_template_parses_to_the_built_in_defaults` |
| A damaged download of the right size is refused and removed, also a resumed one | `a_damaged_download_of_the_right_size_is_refused_and_removed`, `a_resumed_download_is_checked_from_its_first_byte` (`downloader.rs`) |
| A broken download continues where it stopped, and gives up when nothing comes any more | `a_broken_download_continues_where_it_stopped`, `a_server_that_ignores_the_range_does_not_double_the_beginning`, `it_gives_up_after_tries_without_a_byte_and_keeps_what_came` (`fetch.rs`) |
| A model whose download did not end is not listed, also when an older version left it under its final name | `an_unfinished_file_does_not_have_the_name_of_the_model`, `a_complete_file_is_not_downloaded_again_and_another_version_is_replaced` (`downloader.rs`), `a_file_that_an_older_version_left_cut_off_is_recognised`, `a_split_model_needs_all_its_files` (`unfinished.rs`), `scan_leaves_out_a_model_whose_download_did_not_end` (`src/cli/models.rs`) |
| A draft model is never paired with a vision model, with itself or with a model of about its own size | `a_vision_model_never_gets_a_draft_model` (`speculative.rs`), `a_model_is_never_its_own_draft`, `a_draft_of_more_than_half_the_targets_size_is_not_used` (`draft_pairs.rs`) |
| `[speculative]` is honoured when the config file is outside the data dir | `speculative_settings_come_from_the_loaded_config_not_the_data_dir` |
| Startup, engine spawn and `lmforge stop` never kill a process a stale PID file names by accident | `startup_leaves_a_foreign_process_named_by_a_stale_pid_file_running`, `a_process_started_after_the_file_was_written_is_not_owned`, `the_calling_process_is_never_returned` |
| Leftover engines of this instance are still cleaned up | `startup_kills_its_own_leftover_engine`, `a_recorded_process_using_the_data_dir_is_owned` |
| `~/.lmforge` does not claim processes of `~/.lmforge-dev` | `a_directory_whose_name_only_starts_like_ours_is_not_owned` |
| Every llama.cpp wording for an over-long input becomes 400 `input_too_long` | `an_embedding_over_the_context_is_reported_as_input_too_long`, `a_pair_over_the_context_is_reported_as_input_too_long`, `llama_server_oversize_errors_are_recognised` |
| A LAN client can run models but not manage or stop the daemon without the key | `lan_client_may_run_models_and_read_state_without_key`, `lan_client_needs_key_for_management`, `shutdown_is_refused_to_other_machines_even_with_the_key` |
| With an admin key set, the API key runs models but does not manage or stop the daemon | `decision_matrix_with_an_admin_key`, `api_key_cannot_manage_when_an_admin_key_is_set`, `shutdown_needs_the_admin_key_on_a_closed_daemon` |
| The command line works with a daemon that trusts no network, and says so when it is refused | `commands_work_with_a_daemon_that_wants_the_key`, `a_refused_command_says_why_and_not_that_nothing_runs` (`tests/cli_daemon_client.rs`) |
| A proxy on the daemon's machine opens nothing without a key, if it adds a proxy header | `a_request_through_a_proxy_is_not_trusted_by_its_address`, `a_proxy_on_the_same_machine_opens_nothing_without_a_key`, `proxy_headers_count_whatever_they_contain` |
| Without an admin key, the API key still does everything | `decision_matrix`, `a_blank_admin_key_is_no_admin_key` |
| Other users of the machine cannot read the keys in `config.toml` (Linux, macOS) | `config_file_is_readable_by_its_owner_only` |
| A web page of another origin can neither read from the daemon nor change it | `only_known_pages_may_read_responses`, `text_plain_post_from_a_foreign_page_is_refused_and_changes_nothing` |
| DNS rebinding does not get around that | `a_rebound_domain_cannot_read_anything_without_the_key` |
| The API never returns a key and cannot widen access to itself | `config_get_never_returns_a_key`, `config_post_cannot_change_who_may_call_the_daemon` |
| The container image starts without network, serves `/ui`, runs its own engine, and keeps its data across a restart | `scripts/util/test-docker-image.sh` (E2E workflow) |
| The daemon uses the engine `LMFORGE_LLAMACPP_BIN` names instead of installing one | `an_engine_named_by_the_environment_counts_as_installed` |
| The dashboard loads, navigates and saves settings under `/ui` | `ui/e2e/dashboard.spec.ts` (E2E workflow, Chromium against a real daemon) |
| The dashboard talks only to the daemon that served it, and works from an address browsers call insecure | `every page works without a key, except for the logs`, `the page is as insecure as one from another machine` (`ui/e2e/remote.spec.ts`) |
| A change from another machine asks for the key, refuses a wrong one, and changes nothing when cancelled | `saving a setting asks for the key, refuses a wrong one, then saves`, `cancelling changes nothing and does not ask again by itself` (`ui/e2e/remote.spec.ts`) |
| The dashboard works with the API key and asks for the admin key when a change needs it | `the API key opens the page, and a change then asks for the admin key` (`ui/e2e/remote.spec.ts`) |
| The dashboard never stores the key or puts it in a URL, and never sends it to Hugging Face | `the key fills in what was refused, and is gone after a reload` (`ui/e2e/remote.spec.ts`), `never goes to Hugging Face` (`ui/src/lib/http.test.ts`) |
| The dashboard's status stream recovers from a lost or silent connection | `ui/src/lib/sse.test.ts` |
| In the desktop app a stream arrives in order and while it is written, and a lost connection is an error | `a_stream_arrives_in_order_and_while_it_is_still_being_written`, `a_connection_lost_in_the_middle_is_an_error_and_not_the_end` (`engine_client.rs`), `ui/src/lib/desktop.test.ts` |
| Stopping a chat or leaving a page closes the connection to the daemon | `cancelling_closes_the_connection`, `a_page_that_is_gone_cancels_a_request_that_has_no_answer_yet` (`engine_client.rs`) |
| The page of the desktop app cannot send the key to another host | `a_path_cannot_name_another_host`, `a_redirect_is_not_followed` (`engine_client.rs`) |
| A click made just before a switch reaches neither daemon | `after_a_switch_the_old_page_reaches_neither_engine` (`engine_client.rs`) |
| No command of the desktop app gives the page a key, and `connections.json` holds none | `never shows a saved key, and keeps it when only the name changes` (`ui/src/routes/connections/page.test.ts`), `connections_and_the_one_in_use_survive_a_restart` (`connections.rs`) |
| A key goes only to the address it was entered for, and not to something that is not LMForge | `a_key_belongs_to_one_address` (`keys.rs`), `something_else_at_the_address_never_gets_the_key` (`probe.rs`) |
| Without a key store the desktop app still works, and says how long the key lasts | `without_a_store_a_key_lasts_until_the_app_closes` (`keys.rs`), `says so when it lasts only until the app closes` (`ui/src/lib/connections.test.ts`) |
| "Test connection" tells the reasons apart | `each_answer_of_an_engine_is_told_apart`, `an_address_where_nothing_listens_is_unreachable` (`probe.rs`) |
| The desktop app starts and stops only the daemon on its own computer, also through a tunnel | `only_the_engine_on_this_computer_is_started_and_stopped` (`ui/src-tauri/src/lib.rs`), `can be started only if it is the one on this computer, not a tunnel` (`ui/src/lib/connections.test.ts`) |
| The desktop app says when it and the daemon are of different versions, and what to update | `ui/src/lib/version.test.ts`, `warns, can be dismissed, and comes back when the engine changed` (`VersionBanner.test.ts`) |
| "Test connection" names a refused certificate and a proxy that does not reach the daemon | `a_refused_certificate_is_told_apart_from_no_answer`, `an_engine_that_is_not_ready_is_no_proxy_without_an_engine` (`probe.rs`) |
| https works with a client that trusts the certificate, which then counts by its own address; a silent client blocks nobody | `answers_a_client_that_trusts_the_certificate_and_knows_its_address`, `a_client_that_says_nothing_does_not_keep_others_waiting` (`tests/tls.rs`) |
| The app accepts only the certificate the user compared, and warns when it changes | `only_the_certificate_the_user_compared_is_accepted` (`certificate.rs`), `trusts a certificate only after the user compared its fingerprint`, `warns when the certificate is not the trusted one any more` (`ui/src/routes/connections/page.test.ts`) |
| Only the https port is announced, and a found engine only fills in the form | `announces_the_https_port_and_only_an_address_it_listens_on` (`src/server/discovery.rs`), `fills in an engine found on the network, and offers no known one` (`page.test.ts`) |
| The key of a certificate LMForge made is readable by its owner only | `the_certificate_stays_until_it_is_renewed_and_its_key_is_private` (`tests/tls.rs`) |
| A damaged list of engines is kept and named, not overwritten | `a_damaged_file_is_kept_aside_and_named` (`connections.rs`) |
| The desktop app finds `lmforge` when it was not opened from a shell | `the_install_folders_follow_the_path_of_the_user`, `the_service_names_the_binary_it_starts` (`ui/src-tauri/src/lib.rs`) |
| The tray counts the loaded models, and a refusal is not taken for a status | `the_tooltip_counts_the_loaded_models` (`tray.rs`), `a_refusal_or_failure_is_not_taken_for_a_status` (`ui/src-tauri/src/lib.rs`) |
| Other sites cannot put the dashboard in a frame; a missing script is a 404, not a page | `a_folder_serves_the_dashboard`, `the_binary_serves_the_dashboard` |
| Every install has the dashboard, from the binary alone | step "dashboard" in `scripts/util/e2e-core.{sh,ps1}`; the E2E workflow deletes the bundle folder first |
| After an upgrade the browser shows the new dashboard | `an_unchanged_file_is_not_sent_again` (every page is checked by `ETag`; only files with a hash in their name are kept) |
| A failed upgrade changes nothing: the engine that runs stays up until the new file is there and is a program | step "failed upgrade" in `scripts/util/e2e-core.{sh,ps1}`: a missing file, a text file, a version that does not exist |
| `enable_thinking`, the switch of other servers, does the same as `think` on every engine | `enable_thinking_means_the_same_as_think_on_every_engine`, `think_and_the_template_kwargs_win_over_enable_thinking` |
| A rerank answer never names a document that was not sent, and long documents are tokenised in parallel | `a_result_for_a_document_that_was_not_sent_is_refused`, `long_documents_are_fitted_at_the_same_time_and_keep_their_places` |
| In a container or a systemd unit with a memory limit, the limit counts, and the page cache in it as available | `hardware::ram` tests; step "counts the memory limit" in `scripts/util/test-docker-image.sh` |
| `lmforge pull` before `lmforge init` picks the format for the hardware (MLX on a Mac) | `without_usable_hardware_json_the_format_follows_the_hardware_found_now` |
| `lmforge stop` lasts although a service is installed, and `lmforge start` works after it, on Windows in a pipe as well | steps "stop lasts" and "start again" in `scripts/util/e2e-core.{sh,ps1}` |
| Another program on the port is not taken for the daemon | `only_an_lmforge_daemon_counts_as_an_answer` (`src/cli/service.rs`) |
| Ollama clients get Ollama's answers: streamed by default, one last line, the name they asked for, engine errors as errors and as text | `tests/ollama_api.rs` |
| Token counts of an answer with a thinking budget cover both engine calls and the client's prompt once | `an_answer_from_two_calls_has_the_counts_of_both`, `a_stream_from_two_calls_ends_with_the_counts_of_both_when_asked` (`tests/thinking_budget_context.rs`) |
| Unloading frees a model in oMLX too, and `keep_alive` counts per request there | `unloading_a_model_frees_it_in_omlx_under_its_own_name`, `idle_models_go_by_the_keep_alive_of_their_last_request_and_busy_ones_stay` (`src/engine/shared_server.rs`) |
| A model that the engine silently serves from the CPU is reported | `a_model_the_engine_serves_from_the_cpu_is_noticed_for_this_start_only` (`src/engine/process_pool.rs`) |
| The thinking panel follows the thinking, and stays where the user scrolled while the answer comes in | `ui/src/routes/playground/page.test.ts` |
| No dependency has a known vulnerability | CI job "Known vulnerabilities" (`cargo audit`, `npm audit` for what ships) |
| Models are not deleted while their engine runs | `models_stay_when_their_engine_does_not_stop` (`tests/storage_apply.rs`) |
| An error shows what the engine wrote in this start, not in an earlier one | `the_stderr_tail_leaves_out_earlier_starts` (`src/logging/rotation.rs`) |
| The container does not run as root, and a volume of an older image can be handed over | `scripts/util/test-docker-image.sh` |
| Stopping the daemon does not wait for live streams, but for answers on their way | `an_open_live_stream_does_not_keep_the_daemon_from_stopping`, `an_answer_on_its_way_is_finished_first` (`tests/shutdown.rs`) |
| No page has a serious accessibility violation | `no page has a serious accessibility violation` (`ui/e2e/dashboard.spec.ts`), `the banner and the dialog are accessible` (`ui/e2e/remote.spec.ts`) |
| A release text has every install, upgrade and uninstall command | `scripts/util/release-notes.sh`, run by the release workflow before it builds anything |
| Saving a setting keeps comments and edits by hand | `only_the_changed_line_differs`, `a_value_edited_by_hand_since_the_start_stays` (`src/config/edit.rs`) |
| `/ui` can be turned off | `an_empty_setting_turns_the_dashboard_off`, `scripts/util/test-docker-image.sh` |
| Saving settings writes to the config file the daemon loaded | `config_round_trip_changes_the_setting_and_keeps_the_keys` |

## 8. Decisions index

| Decision | Record |
|---|---|
| Engines are tiered default / opt-in / experimental; only `default` is auto-selected | [ADR-001](../architecture/ADR-001-engine-tiers.md) |
| `/lf/engines` contract and the UI tier switcher | [ADR-002](../architecture/ADR-002-engines-endpoint.md) |
| Engine failures surface through `last_errors` / `stderr_tail`; a missing shared library is a typed `user_error` | [ADR-003](../architecture/ADR-003-last-errors-surface.md) |
| Linux NVIDIA uses LMForge-built CUDA tarballs, self-contained apart from glibc, libstdc++, libgcc_s and `libcuda`; published objects are immutable and rebuilds get a new bundle id | [ADR-004](../architecture/ADR-004-cuda-variant-pipeline.md) |
| Speculative decoding is MTP-first | [ADR-005](../architecture/ADR-005-speculative-decoding.md) |
| Residency: SharedServer (oMLX) vs ProcessPool (llama.cpp) | [ADR-006](../architecture/ADR-006-engine-residency.md) |
| Thinking is a two-call budgeted pipeline | [ADR-007](../architecture/ADR-007-thinking-pipeline.md) |
| "Pool" is a residency strategy, not a subsystem | [ADR-008](../architecture/ADR-008-pool-residency.md) |
| Low-VRAM discrete GPU admission and offload | [ADR-009](../architecture/proposals/ADR-009-low-vram-discrete-admission.md) (proposed) |
| The Linux user service starts at boot via systemd linger, enabled without sudo when polkit allows | [ADR-010](../architecture/ADR-010-linux-service-starts-at-boot.md) |
| Routes have authorization tiers; `Origin` and `Host` are checked; access settings change only in the file | [ADR-011](../architecture/ADR-011-api-authorization-tiers.md) |
| The browser dashboard talks to the daemon that served it and keeps the API key in memory only | [ADR-012](../architecture/ADR-012-ui-remote-connections.md) |
| Requests of the desktop app go through its Rust side | [ADR-012, amendment](../architecture/ADR-012-ui-remote-connections.md#amendment-the-desktop-app-2026-12-28) |
| The desktop app uses one daemon at a time and keeps keys in the key store of the operating system | [ADR-012, amendment](../architecture/ADR-012-ui-remote-connections.md#amendment-the-desktop-app-2026-12-28) |
| The dashboard is compiled into release binaries, behind a cargo feature | [ADR-013](../architecture/ADR-013-dashboard-in-the-binary.md) |
| A request through a proxy has an unknown address and is not trusted by it | [ADR-011, amendment](../architecture/ADR-011-api-authorization-tiers.md#amendment-requests-through-a-proxy-2026-12-28) |
| An optional admin key; `api_key` then only runs models | [ADR-014](../architecture/ADR-014-scoped-api-keys.md) |
| Memory limits lower what admission sees as free, for llama.cpp only | [ADR-015](../architecture/ADR-015-memory-limits.md) |
| https has a port of its own; the app trusts a certificate the engine made after the user compared its fingerprint | [ADR-016](../architecture/ADR-016-built-in-https.md) |
| Engines with https announce themselves; the app searches on a click and trusts nothing it finds | [ADR-017](../architecture/ADR-017-find-engines.md) |
| Versions are pinned and recorded; upgrades are separate changes | [versions.md](../versions.md) |

**Open decisions**

- An Apple developer signature for the desktop app; without one macOS asks for the login password after each update.

## 9. Gotchas and runbook

| Trap | Why | What to do |
|---|---|---|
| `lmforge --data-dir X init` rewrites the **real** `~/.lmforge/config.toml` | the bootstrap config path is fixed at `~/.lmforge/config.toml` regardless of `--data-dir` (`bootstrap_config_path` in `src/config/mod.rs`), and `init --data-dir` pins `data_dir` into it | isolate dev and test instances with `LMFORGE_CONFIG` or `--config` as well as `--data-dir` |
| A new Rust release turns `main` red with no code change | new clippy lints fire on code that used to pass; CI used to install the latest stable | the compiler is pinned in `rust-toolchain.toml`; upgrade it deliberately and fix new lints in the same change |
| `swiftc` ignores `MACOSX_DEPLOYMENT_TARGET` | it targets the build host's OS unless given `-target`, so the GPU probe silently required the build machine's macOS | `build.rs` derives `-target` from the variable (default 12.0, the probe's API floor); check with `vtool -show-build` |
| A headless Linux host has no API after reboot | the user unit runs only while the user's service manager does, which needs a login session unless linger is on | `lmforge service status` shows `Linger`; run the printed `sudo loginctl enable-linger <user>` |
| A container exits right after "LMForge started" | `lmforge start` detaches, and a container ends with its first process | always pass `--foreground` when overriding the image's command |
| A container stops with "Permission denied" after an upgrade | the image runs as user 10001; volumes of images up to v0.3.2 belong to root | hand the volume over once (README, "Container image") |
| `lmforge start \| Out-Null` never returns on Windows | a pipe ends when its last holder closes it, and `Command::spawn` gives a child every inheritable handle, so the daemon held the pipe. Up to v0.3.2 | start detached processes through `spawn_detached` (`src/util/subprocess.rs`) |
| "No CA certificates were loaded from the system" | the TLS library refuses to build a client without them, even for plain HTTP | install `ca-certificates`. In code: `local_client` for this machine, `internet_client` for downloads (`src/util/net.rs`) |
| An old binary gives `api_key` full rights again | v0.3.0 and earlier do not know `admin_key` and ignore it | change `api_key` before a downgrade |
| Behind nginx on the same machine everyone may manage the daemon | its requests come from loopback, and unlike most proxies nginx adds no header that gives it away unless configured to | `trusted_networks = []`, and check that `/lf/logs/list` without a key gives 401 ([REMOTE_ACCESS.md](./REMOTE_ACCESS.md)) |
| `/ui` is a blank page | SvelteKit writes absolute URLs into a single-page bundle, so one built for the desktop app asks the daemon for `/_app/…` | build with `npm run build:web`; the daemon warns at startup about the wrong bundle. In UI code, wrap links in `resolve()` and static files in `asset()` from `$app/paths`, and compare `page.route.id`, not the URL |
| A script that calls Vite's `build()` succeeds and writes no bundle | SvelteKit 3 runs the adapter in Vite's app build, which `vite build` does and `build()` does not | `createBuilder()` and `buildApp()`, as in `ui/scripts/build-web.mjs` |
| `/ui` answers 404 | the daemon was built without the feature `dashboard` and finds no `ui/build-web` in its checkout, or `LMFORGE_UI_DIR` is set but empty; the startup log says so | `npm run build:web` in `ui/`, then `cargo build --features dashboard` |
| UI code works on `localhost` and fails from another machine | a page opened as `http://<address>` is not a secure context: `crypto.randomUUID`, `navigator.clipboard` and others do not exist there | avoid them or fall back; the remote browser tests run on such a page |
| A request to a closed port of the same machine takes two seconds on Windows | Windows tries to connect again before it reports the refusal | give connecting a limit of its own (`src/cli/daemon_client.rs`); a timeout alone does not mean that something listens |
| https works on the engine's machine and times out from others, on macOS | the firewall holds back connections to a new or changed unsigned binary until somebody answers its question; the port accepts, and nothing follows | allow `lmforge` under Network → Firewall; test over the network with a Linux engine |
| `cargo test` and `cargo clippy` say nothing about the desktop app | the workspace has two members, and without `-p` cargo takes only the root one | add `-p lmforge-ui`; CI does so in the job "Desktop app" |
| The desktop app panics with "state not managed" at start | Tauri opens the windows of `tauri.conf.json` before it calls `setup`, and the page asks for the connections at once | manage state between `build()` and `run()`, as `connect` in `ui/src-tauri/src/lib.rs` does |
| An action of the desktop app works after installing it and fails later | the installer opens the app from a shell with a full `PATH`; the Dock, Finder and desktop menus do not (macOS gives `/usr/bin:/bin:/usr/sbin:/sbin`), so `lmforge` and Homebrew's oMLX are not found | start programs through `lmforge_command` (`ui/src-tauri/src/lib.rs`), which adds the install folders; test by opening the app from Finder or a menu |
| Two quantizations of one GGUF repo answer the same | up to v0.3.0 they were pulled into one folder, and the largest file in it is loaded (§5) | `lmforge models unload`, then `lmforge models scan`; `start` and `doctor` name the folders |
| A vision model answers text, but every image request is a 500 "failed to process speculative batch" | up to v0.3.0 it got a draft model when `qwen3:0.6b:4bit` was installed; a draft model has no vision projector and cannot decode the image | upgrade; on v0.3.0 set `mode = "off"` under `[speculative]` or remove the small model |
| After a reboot a model is several times slower and uses no GPU memory | the service got a request before the NVIDIA driver had loaded; llama.cpp then runs on the CPU without an error (`no usable GPU found` in the engine's log) and stays there. Up to v0.3.2 | `lmforge models unload`; later versions wait (`wait_for_driver_after_boot` in `src/hardware/vram.rs`) and report a model on the CPU in `last_errors` |
| CI fails in "Known vulnerabilities" with no change to the dependencies | a new advisory was published for a version in a lockfile | `cargo update -p <crate>` for the named crate only: a full `cargo update` moves Tauri, whose crate and JS versions must match |
| A model answers nonsense, such as `GGGG…` | possibly a damaged weights file: up to v0.3.0 downloads were checked by size only, because the checksum header is on the redirect and the HTTP client had followed it | compare the file's sha256 with the one on its Hugging Face page. Different: `lmforge models remove <id>`, then `lmforge pull <id>`. The same: load the model again, and keep the engine log |
| A name that stood for a shared folder (`qwen3-0.6b-gguf`) is unknown after a scan | the folder is gone; each quantization has its own | use the shortcut or the name of the new folder |
| A test writes to the developer's real `~/.lmforge` | code that builds an `LmForgeConfig` without `config_path` falls back to the default file, so `save()` lands there | point `LMFORGE_CONFIG` and `LMFORGE_DATA_DIR` at a temp dir in every test binary that can reach `save()`, as `tests/access_control.rs` and `tests/storage_apply.rs` do |
| A PID file names a process that is not LMForge's | PID files survive a crash or power cut and PIDs are reused; services started at boot get nearly the same PIDs every time, so the file can even name the new daemon itself | never kill on a PID file alone: `util::pid_file::owned_process` also requires that it is another process, older than the file, with a command line of this instance |
| A Homebrew formula prompt aborts `lmforge init` on macOS | `brew install` runs with a closed stdin, and oMLX ≥ 0.8 asks whether to skip its custom kernels | answer reviewed prompts per engine with `brew_install_answer` in `data/engines.toml`; never answer blindly |
| Republishing an engine tarball under the same name breaks existing installs | sha256 pins are compiled into each released binary (`data/engines/llamacpp/variants-manifest.json`, `SHA256SUMS`) | bump `bundle_revision` in `scripts/llamacpp-cuda/variants.conf` (publishes as `<tag>rN`); `publish-r2.sh` and the CUDA workflow refuse to overwrite a key |
| A bundle grows by hundreds of MB with no new content | `cp -L` (or a strip/patchelf pass over symlinks) turns version symlinks into full copies | stage libraries with `cp -P`, touch regular files only; the gate flags dangling links |
| `ldd` in the build container says a bundle is complete when it is not | it resolves against the container's own system libraries; `libgomp.so.1` passed that way and was missing on Ubuntu server images | gate on `NEEDED` entries with `check-bundle-deps.sh` (readelf + allowlist), never on `ldd` in the builder |

## 11. Changelog

| Date | PR | Change |
|---|---|---|
| 2027-01-02 | PR-36 | v0.3.4: version and release text |
| 2027-01-02 | PR-35 | RAM is what the cgroup allows; `pull` works before `init` on a Mac; the app names the firewall when a found engine does not answer |
| 2027-01-02 | PR-34 | `enable_thinking` is read as `think`; rerank tokenises four documents at a time and refuses an index the engine made up |
| 2027-01-02 | PR-33 | `install-core.*` gets and checks the new file before it stops the engine; a failed upgrade changes nothing |
| 2027-01-02 | PR-32 | A file is called `<name>.part` until its download is complete and checked; `models scan` leaves out models whose download did not end |
| 2027-01-01 | PR-31 | The Engines page offers no certificate to trust while a test runs, and drops the result of a test when the address has changed |
| 2027-01-01 | PR-30 | v0.3.3: version, release text, and a trial run of the release workflow without a tag |
| 2027-01-01 | PR-29a | The install lifecycle is tested on ARM Linux, in CI and with the file of a release |
| 2027-01-01 | PR-29 | Downloads of models and engines continue after a dropped connection, and have no time limit as a whole |
| 2027-01-01 | PR-28 | UI without deprecated Svelte syntax: runes in every component, `class={[…]}`, `{const …}`, `{@render}`, `{@attach}`; a warning of `svelte-check` fails CI |
| 2027-01-01 | PR-27 | Desktop app on Tauri 2.13; the bundle formats are listed in `ui/src-tauri/tauri.conf.json` instead of "all" |
| 2027-01-01 | PR-26 | Answers with a thinking budget have `usage`, in streams too when asked; errors of `/api/chat` and `/api/generate` are a text, as Ollama's |
| 2026-12-31 | PR-25 | UI on SvelteKit 3, Vite 8 and TypeScript 6; its settings are in `ui/vite.config.js`, and shared code is imported as `#lib/<file>` with the file's extension |
| 2026-12-31 | PR-24 | `/api/generate` applies the chat template and answers in Ollama's format; `/api/chat` streams when `stream` is absent; whole numbers such as `300.0` are accepted as `keep_alive` |
| 2026-12-31 | PR-23 | Unloading and per-request `keep_alive` work with oMLX; a model that runs on the CPU although there is a GPU is reported; dependencies without known vulnerabilities, checked in CI |
| 2026-12-31 | PR-22 | The desktop app finds engines with https on the same network; `[tls] announce = false` turns the announcement off |
| 2026-12-31 | PR-21 | https on a second port (`[tls]`), with the user's certificate or one LMForge makes; `lmforge tls` shows its fingerprint, and the desktop app trusts it after a comparison |
| 2026-12-31 | PR-20a | `service stop` and `restart` take seconds also while the dashboard or the app is open |
| 2026-12-31 | PR-20 | Saving settings changes their lines in `config.toml` and keeps comments and edits by hand |
| 2026-12-31 | PR-19 | Text in the UI has a contrast of at least 4.5:1, and the accessibility test has no exceptions left; Node 26 everywhere; development dependencies without critical findings; the release workflow takes its text from `docs/releases/` and refuses a tag without it |
| 2026-12-31 | PR-18 | `lmforge stop` lasts when a service is installed, and `start` uses the service; status and installers follow `port` and `bind_address`; unloading answers when the memory is free; the container runs without root; clearer messages for missing CA certificates, TLS alerts and early engine exits; the daemon's log is one stream, `main` |
| 2026-12-31 | PR-17 | Split GGUF models load; `:f16` and `:6bit` fetch one file; `keep_alive` 0 unloads and -1 keeps; models without an index are found at start; a request right after boot waits for the GPU driver |
| 2026-12-31 | PR-16 | On Linux and macOS the app waits for the restarted daemon before it reads the settings again |
| 2026-12-30 | PR-15 | v0.3.2 release notes |
| 2026-12-30 | PR-14 | `/lf/status` and the Overview show the measured GPU memory of a loaded model, not the plan; the Overview counts other programs; Settings → Memory says what a limit leaves for them |
| 2026-12-30 | PR-13 | Memory limits can be set under Settings → Memory, in the app and at `/ui`; `/lf/config` reports that a changed limit waits for a restart |
| 2026-12-30 | PR-12 | The remote access guide shows how to add an engine in the desktop app; release texts carry the install, upgrade and uninstall commands |
| 2026-12-29 | PR-11d | Model downloads are compared with the checksum Hugging Face publishes; the check existed but never saw one |
| 2026-12-29 | PR-11c | Vision models never get a draft model, so image requests work next to `qwen3:0.6b:4bit`; a model is no longer its own draft |
| 2026-12-29 | PR-11b | The desktop app names the engine in use on a button above the status row of the sidebar; its menu switches and manages engines |
| 2026-12-29 | PR-11a | The desktop app starts and restarts the engine when it was opened from the Dock, Finder or a desktop menu |
| 2026-12-28 | PR-11 | v0.3.1 release notes; the platform matrix runs on the draft's files before anything is published, so the test scripts can install a ready desktop package (`LMFORGE_UI_LOCAL`) |
| 2026-12-28 | PR-10 | Requests that show they came through a proxy are no longer trusted by their address: they need a key, and cannot stop the daemon |
| 2026-12-28 | PR-09b | Guide for remote access with a tunnel or a reverse proxy; the desktop app warns when it and the daemon are of different versions, and its connection test names certificate and proxy problems |
| 2026-12-28 | PR-09a | Commands send the key to the daemon, so they work with `trusted_networks = []`; `lmforge status` no longer says "not running" when it is refused |
| 2026-12-28 | PR-07b | The desktop app connects to daemons on other machines: a list of engines, keys in the system's key store, a connection test; starting and stopping stays with the own computer |
| 2026-12-28 | PR-07a | Requests of the desktop app go through its Rust side; page status and tray come from one poll, the tray counts loaded models; CI lints and tests the desktop app on Linux and Windows |
| 2026-12-27 | PR-08b | Each GGUF quantization is pulled into its own folder; `models scan` separates the ones that share a folder, `start` and `doctor` name them; measured GPU memory is kept per weights file |
| 2026-12-27 | PR-08a | Memory limits, `log_level` and `RUST_LOG` work; five settings without effect and `lmforge.yaml` are gone; the RAM total is read live; `doctor` and `engine list` name the llama.cpp build that runs; `models scan` restores shortcuts and removing a model keeps files that another one uses |
| 2026-12-27 | PR-08 | An optional `admin_key`: with it, `api_key` runs models but no longer manages the daemon; `config.toml` is readable by its owner only |
| 2026-12-27 | PR-06a | The dashboard is part of the binary, so every install serves `/ui`; an empty `LMFORGE_UI_DIR` turns it off |
| 2026-12-27 | PR-06 | The dashboard at `/ui` works from another machine: it calls the daemon that served it, asks for the API key when one is needed, and carries a content security policy |
| 2026-12-25 | PR-05 | v0.3.0 release notes complete; oMLX 0.8.9 is the validated version; the installers print an upgrade command that works (`curl … \| LMFORGE_UPGRADE=1 bash`) |
| 2026-12-25 | PR-05a | Thinking chats keep their answer: the thinking budget is lowered to fit the loaded context (llama.cpp), and the non-streaming path retries a dropped answer request once |
| 2026-12-25 | PR-05b | The E2E thinking gate finds `lmforge` in the installer's folders, so it also runs right after a first install |
| 2026-12-25 | PR-05c | Non-streaming chats: thinking stops after 90 s and the answer follows; the total limit is 300 s, as without thinking (was 120 s) |
| 2026-12-25 | PR-04b | The container image builds again, stays up, and runs the pinned llama.cpp from the image; CI builds and tests it |
| 2026-12-25 | PR-04a | The dashboard loads at `/ui`: a separate web bundle with base path `/ui`; dashboard checks, tests and browser tests run in CI |
| 2026-12-25 | PR-04 | Routes have authorization tiers; `Origin` and `Host` checks; `/lf/config` hides the key and refuses access settings; settings saved over the API go to the loaded config file |
| 2026-12-25 | PR-03a | Stale PID files no longer get unrelated processes killed; look-alike data dirs are told apart; b9861's context-size error maps to `input_too_long`; a fractional `keep_alive` is a 400 |
| 2026-12-25 | PR-03 | `init` writes a commented default `config.toml` when there is none; `[speculative]` is read from the loaded config file instead of `<data_dir>/config.toml` |
| 2026-12-23 | PR-02 | Linux service starts at boot: `service install` enables systemd linger without sudo or prints the one admin command; status, doctor and installer report it |
| 2026-12-23 | PR-01b | CUDA bundles `b9861r3` keep version symlinks: cuda12 986 MB download / 1363 MB installed (was 1261 / 1686) |
| 2026-12-22 | PR-01 | CUDA bundles `b9861r2` ship `libgomp` and pass an allowlist gate; missing host libraries are reported at install, in `doctor` and as a typed load error |
| 2026-12-22 | PR-00b | oMLX ≥ 0.8 installs unattended again (`brew_install_answer = "y"` keeps the generic kernels) |
| 2026-12-22 | PR-00a | CI repaired: Rust pinned to 1.100.1, macOS jobs on `macos-15` with minimum macOS 14, GPU probe built with an explicit target |
| 2026-12-22 | PR-00 | Mental model created (§1, §2, §8, §9, §11); `docs/versions.md` records current pins |
