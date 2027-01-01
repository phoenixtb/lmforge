# Pinned versions

The versions LMForge builds and tests against, recorded at v0.3.0. Upgrading any of them is its own change that
updates this file in the same commit. The lockfiles are authoritative for everything not listed here:
`Cargo.lock` (root workspace: daemon + `ui/src-tauri`) and `ui/package-lock.json`.

"Requirement" is what the manifest allows; "Resolved" is what the lockfile pins.

## Toolchains

| Tool | Version | Source |
|---|---|---|
| Rust | 1.100.1 (with rustfmt, clippy); every workflow installs it from the toolchain file | `rust-toolchain.toml` |
| Container base images | `rust:1.100.1-slim-bookworm`, `node:26-bookworm-slim`, `debian:bookworm-slim` | `Dockerfile`; `scripts/util/test-docker-image.sh` checks the Rust version against the toolchain file |
| Rust edition | 2024 | `Cargo.toml`, `ui/src-tauri/Cargo.toml` |
| Node.js | 26 (LTS), everywhere | `.github/workflows/`, `Dockerfile` |
| macOS minimum (release binaries) | 14.0 (`MACOSX_DEPLOYMENT_TARGET`; `build.rs` passes it to `swiftc` as `-target`) | `.github/workflows/release.yml` |
| npm | lockfile v3 | `ui/package-lock.json` |

## Daemon (root crate)

| Library | Requirement | Resolved | Role |
|---|---|---|---|
| tokio | 1.50 | 1.54.2 | async runtime |
| axum | 0.8 | 0.8.8 | HTTP server |
| tower / tower-http | 0.5 / 0.6 | 0.5.3 / 0.6.8 | middleware (CORS, static `/ui`) |
| reqwest | 0.13 | 0.13.2 | outbound HTTP (downloads, engine proxy) |
| serde / serde_json | 1.0 / 1.0 | 1.0.228 / 1.0.158 | serialisation |
| toml | 1.1 | 1.1.0 | `config.toml`, `engines.toml` |
| tokio-rustls | 0.26 | 0.26.4 | https listener (rustls 0.23.49 with aws-lc-rs) |
| mdns-sd (also in `src-tauri`) | 0.23 | 0.23.1 | announces and finds engines on the network |
| rcgen | 0.14 | 0.14.12 | makes the certificate for https |
| toml_edit | 0.25 | 0.25.8 | changes settings in `config.toml` and keeps its comments |
| clap | 4.6 | 4.6.0 | CLI |
| tracing / tracing-subscriber | 0.1 / 0.3 | 0.1.43 / 0.3.23 | structured logs |
| metrics / metrics-exporter-prometheus | 0.24 / 0.18 | 0.24.6 / 0.18.3 | `/metrics` |
| sysinfo | 0.38 | 0.38.4 | hardware probe |
| nix | 0.30 | 0.30.1 | Unix signals and process control |
| ipnetwork | 0.20 | 0.20.0 | `trusted_networks` CIDRs |
| rust-embed (feature `dashboard`) | 8.14 | 8.14.0 | dashboard files inside the binary |
| wiremock (dev) | 0.6 | 0.6.5 | HTTP stubs in tests |
| tempfile (dev) | 3.19 | 3.19.1 | test fixtures |

## Desktop UI (`ui/`)

| Library | Requirement | Resolved | Role |
|---|---|---|---|
| svelte | ~5.64.0 | 5.64.0 | UI framework (runes) |
| @sveltejs/kit | ^3.7.1 | 3.7.1 | app framework (SPA via `adapter-static` 4.0.3 and `vite-plugin-svelte` 7.4.0) |
| vite | ^8.4.6 | 8.4.6 | bundler / dev server |
| typescript | ~6.0.3 | 6.0.3 | type checking; 7 is out, but `svelte-check` calls its support experimental |
| svelte-check | ^4.8.2 | 4.8.2 | Svelte type checks |
| vitest | ^5.1.2 | 5.1.2 | unit tests (with `@testing-library/svelte` 5.4.2, `jest-dom` 8.0.0, jsdom 31.3.0) |
| @playwright/test (dev) | ^1.66.1 | 1.66.1 | browser tests of the dashboard at `/ui` |
| @axe-core/playwright (dev) | ^4.14.1 | 4.14.1 | accessibility checks in those tests |
| @tauri-apps/api | ~2.13.0 | 2.13.0 | Tauri JS bridge |
| @tauri-apps/cli | ~2.13.1 | 2.13.1 | Tauri build |
| tauri (crate) | 2.13 | 2.13.1 | desktop shell (`tauri-build` 2.8.1); still GTK 3 and webkit2gtk 4.1 on Linux |
| tauri plugins | dialog 2.9, opener 2.7, os 2.4 | dialog 2.9.0, opener 2.7.3, os 2.4.0 | crate and JS package versions match |
| reqwest (in `src-tauri`) | 0.12 | 0.12.28 | every request of the desktop app to the daemon; TLS trusts the certificates of the operating system |
| rustls (in `src-tauri`) | 0.23 | 0.23.49 | accepts a certificate by its fingerprint, with aws-lc-rs; must be the version reqwest uses |
| keyring (in `src-tauri`) | 4.2 | 4.2.0 | keys of daemons in Keychain, Windows Credential Manager or a Secret Service |

## Engines

| Engine | Version | Source |
|---|---|---|
| llama.cpp (upstream builds: macOS, Windows, Linux cpu/vulkan) | b9861 | `data/engines.toml` (`release_url`), `data/engines/llamacpp/SHA256SUMS` |
| llama.cpp (LMForge CUDA bundles `cuda12`/`cuda13`) | b9861 | `data/engines/llamacpp/variants-manifest.json` |
| oMLX | 0.8.9 (min 0.4.4) | `data/engines.toml` |
| SGLang | 0.5.10.post1 | `data/engines.toml` |
| vLLM | 0.21.0 | `data/engines.toml` |
| TabbyAPI / exllamav3 | 0.0.37 (git HEAD of TabbyAPI) | `data/engines.toml` |

## CUDA bundle toolchain

| Variant | CUDA toolkit | Build image | GPU archs | Min driver |
|---|---|---|---|---|
| cuda12 | 12.8.1 | `nvidia/cuda:12.8.1-devel-rockylinux8` | 86, 89, 90, 120 (+120 PTX) | 570.26 |
| cuda13 | 13.1.0 | `nvidia/cuda:13.1.0-devel-rockylinux8` | 86, 89, 90, 100, 120 (+120 PTX) | 590.44.01 |

Source: `scripts/llamacpp-cuda/variants.conf`.
