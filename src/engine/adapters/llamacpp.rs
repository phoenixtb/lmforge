use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::Sender;
use tracing::{debug, info, warn};

use crate::engine::adapter::{ActiveEngine, EngineAdapter, ModelRole};
use crate::engine::speculative::{
    ModelSpecInputs, SpecMode, SpecResolved, SpeculativeConfig, VramBudget, detect_moe_by_name,
    resolve as resolve_spec,
};
use crate::hardware::probe::GpuVendor;
use crate::model::downloader::DownloadProgress;

#[derive(Clone)]
pub struct LlamacppAdapter {
    /// The basename of the binary the installer drops into `<data_dir>/engines/`.
    /// We resolve the absolute path at `start()` time using `data_dir`, so the
    /// adapter doesn't need to know the data dir at construction.
    pub executable: String,
    /// The config.toml the daemon loaded, which is not necessarily in the data
    /// dir. `None` means built-in defaults.
    pub config_path: Option<PathBuf>,
}

impl Default for LlamacppAdapter {
    fn default() -> Self {
        Self {
            executable: "llama-server".to_string(),
            config_path: None,
        }
    }
}

impl EngineAdapter for LlamacppAdapter {
    async fn pull_model(
        &self,
        _repo: &str,
        _dest_dir: &Path,
        _data_dir: &Path,
        _progress_tx: Sender<DownloadProgress>,
    ) -> Result<bool> {
        // llama.cpp's `-hf-repo` flag pulls at startup but has no streaming progress API.
        // Defer to LMForge's Rust downloader for full SSE progress.
        Ok(false)
    }

    fn plan_load(
        &self,
        model_id: &str,
        model_dir: &Path,
        data_dir: &Path,
        role: ModelRole,
        size_bytes: u64,
        free_vram_gb: f32,
    ) -> crate::engine::adapter::LoadPlan {
        use crate::engine::adapter::LoadPlan;

        // Single cached hardware identity (P1a) — replaces a live
        // `detect_platform()` re-probe on every plan_load call.
        let profile = crate::hardware::state::identity(data_dir);

        let gguf_path = find_gguf_file(model_dir);
        let mmproj_path = find_mmproj_file(model_dir);
        let model_size_gb = gguf_path
            .as_deref()
            .map(file_size_gb)
            .filter(|&g| g > 0.0)
            .unwrap_or_else(|| size_bytes as f32 / (1024.0 * 1024.0 * 1024.0));
        let mmproj_size_gb = mmproj_path.as_deref().map(file_size_gb).unwrap_or(0.0);
        let is_vlm = mmproj_path.is_some();

        let mut runtime = plan_runtime(
            profile.gpu_vendor,
            profile.total_ram_gb,
            free_vram_gb,
            model_size_gb,
            mmproj_size_gb,
            is_vlm,
        );

        // Pooled roles run with a known context (see `pooled_plan`); record it
        // in the plan so the footprint, the calibration key and the spawn args
        // all agree. Changing pooled sizing therefore re-keys calibration
        // instead of inheriting a stale (max-only) measurement.
        let facts = crate::model::rerank_head::model_gguf_facts(model_dir);
        let pooled = pooled_plan(role, profile.gpu_vendor == GpuVendor::None, facts.as_ref());
        if let Some(ctx) = pooled.gpu_ctx {
            runtime.ctx_size = ctx;
            runtime.ctx_fitted = false;
        } else if profile.gpu_vendor == GpuVendor::None && !is_vlm {
            runtime.ctx_size =
                cpu_ctx_for_role(runtime.ctx_size, pooled.batch, resolve_cpu_parallel());
        }

        // Spec-dec decision (chat only). The resolver no longer VRAM-gates MTP —
        // the manager folds spec overhead into the footprint and evicts/degrades.
        let spec = if matches!(role, ModelRole::Chat) {
            let models_dir = model_dir.parent().unwrap_or(data_dir);
            let spec_inputs = ModelSpecInputs {
                mtp: load_model_mtp(data_dir, models_dir, model_id),
                is_moe: detect_moe_by_name(model_id),
                has_vision: is_vlm,
            };
            let budget = VramBudget {
                gpu_vendor: profile.gpu_vendor,
                free_vram_gb,
                model_size_gb,
                mmproj_size_gb,
            };
            let hf_repo = load_model_hf_repo(data_dir, models_dir, model_id);
            let draft_ctx = crate::engine::draft_pairs::build_draft_context(
                data_dir,
                models_dir,
                model_id,
                hf_repo.as_deref(),
            );
            let spec_cfg = load_speculative_config(self.config_path.as_deref());
            resolve_spec(spec_inputs, &spec_cfg, budget, draft_ctx.as_ref())
        } else {
            SpecResolved::off("spec-dec applies to chat only")
        };

        let footprint = compute_footprint(
            model_dir,
            model_size_gb,
            mmproj_size_gb,
            &runtime,
            is_vlm,
            profile.gpu_vendor,
            &spec,
            &pooled,
            facts.as_ref(),
        );

        // Second pass: decide full vs partial offload with the same non-weight
        // budget (KV + scratch + GPU context) admission uses, so a load the
        // manager admits without evicting is not then planned as a partial
        // offload — which the host-RAM gate refused on RAM-tight boxes
        // (bge-reranker, 1.5 GB free, flat 1.0 GB headroom → ngl 89 → 503).
        if matches!(
            profile.gpu_vendor,
            GpuVendor::Nvidia | GpuVendor::Amd | GpuVendor::Intel
        ) && ngl_override().is_none()
        {
            runtime.ngl = discrete_ngl(
                free_vram_gb,
                model_size_gb + mmproj_size_gb,
                footprint.base_gb() - footprint.weights_gb,
            );
        }

        LoadPlan {
            footprint,
            spec,
            runtime,
        }
    }

    async fn start(
        &self,
        model_id: &str,
        model_dir: &Path,
        port: u16,
        data_dir: &Path,
        logs_dir: &Path,
        role: ModelRole,
        plan: &crate::engine::adapter::LoadPlan,
    ) -> Result<ActiveEngine> {
        // Resolve the active llama.cpp variant from on-disk state +
        // hardware. `variant::select` picks one of {Cuda12, Cuda13, Vulkan,
        // Cpu} based on what's installed under the variant tree and what
        // the GPU + driver actually support. Falls through to legacy flat
        // layout (and ultimately PATH) when no variant is installed —
        // keeps pre-v0.2.0 setups working through the upgrade.
        //
        // Single cached hardware identity (P1a) — `identity()` probes at most
        // once per process and is shared across every call site in the
        // engine layer, so this no longer double-shells-out to `nvidia-smi`
        // per spawn nor risks observing a different answer than `plan_load`
        // did moments earlier. `profile.vram_gb` here is the box's *total*
        // VRAM capacity (identity), not a live free-VRAM reading — this
        // function's only consumers are variant selection and `--cache-ram`
        // sizing, both of which want identity, not live availability.
        let profile = crate::hardware::state::identity(data_dir);
        let variant_state = crate::engine::installer::scan_variant_state(data_dir, &profile);
        let active_variant = crate::engine::variant::select(&profile, &variant_state);
        let variant_dir = crate::engine::installer::variant_install_dir(data_dir, active_variant);
        let variant_dir_opt = if variant_dir.is_dir() {
            Some(variant_dir.as_path())
        } else {
            None
        };

        let executable = resolve_executable(&self.executable, data_dir, variant_dir_opt);

        // llama-server requires a single .gguf file path, not a directory.
        // Find the largest .gguf file in the model directory.
        let gguf_path = find_gguf_file(model_dir).ok_or_else(|| {
            crate::engine::adapter::EngineLoadError::NotMaterialized(format!(
                "No .gguf file found in model directory: {}. \
                 Pull the model first with: lmforge pull {}",
                model_dir.display(),
                model_id
            ))
        })?;

        info!(
            model_id = %model_id,
            port = port,
            gguf = %gguf_path.display(),
            role = ?role,
            "Spawning llama-server"
        );

        // Per-model log files with size-based rotation; see logging::rotation
        // for the threshold/keep tunables (LMFORGE_ENGINE_LOG_MAX_MB / KEEP).
        let stdout_file =
            crate::logging::rotation::prepare_engine_log(logs_dir, model_id, "stdout")?;
        let stderr_file =
            crate::logging::rotation::prepare_engine_log(logs_dir, model_id, "stderr")?;

        let port_str = port.to_string();
        let gguf_str = gguf_path.to_string_lossy().to_string();

        // Runtime (ngl/ctx) and spec-dec plan were resolved up-front by
        // `plan_load` and threaded in via `plan` so the manager's admission
        // budget and the actual spawn config can never drift. The manager may
        // have downgraded `plan.spec` to Off when VRAM headroom was tight.
        let mmproj_path = find_mmproj_file(model_dir);

        info!(
            model_id = %model_id,
            ngl = plan.runtime.ngl,
            ctx_size = plan.runtime.ctx_size,
            free_vram_gb = plan.runtime.free_vram_gb,
            footprint_total_gb = plan.footprint.effective_total_gb(),
            spec_mode = ?plan.spec.mode,
            "llama.cpp runtime plan"
        );

        let mut args: Vec<String> = vec![
            "--port".to_string(),
            port_str,
            "--model".to_string(),
            gguf_str,
            "-ngl".to_string(),
            plan.runtime.ngl.to_string(),
        ];

        // --cache-ram (b4400+): host-memory prefix cache. KV blocks for prefixes
        // that fall off the GPU cache are kept in pinned host RAM and re-uploaded
        // on hit instead of re-computed. Closes the "agentic prefix-cache" gap
        // that previously favoured vLLM/SGLang — see ADR-001.
        //
        // Chat: memory-tiered budget (`resolve_cache_ram_mib` — min(25% of
        // system RAM, tier cap)). Aggressive enough to help on dev boxes (16 GB
        // RAM → 2 GiB cap), conservative enough to leave headroom for the OS
        // and the model itself.
        //
        // Embed / Rerank: explicitly forced to 0 (`--cache-ram 0`). Upstream
        // llama.cpp b9351+ flips this cache ON by default at 8192 MiB
        // (ggml-org/llama.cpp PR #16391), and its idle-slot save path has no
        // task-type guard — an embed/rerank server never *serves* a cached
        // prefix (every request is a fresh, write-only prompt with no
        // completion to reuse) but still fills the cache on every request
        // (~56 MiB/prompt observed), and the unbounded fill has no ceiling
        // besides the 8 GiB default. Incident: RTX 5060 Ti / 15 GB RAM box —
        // the embed llama-server's host RSS ballooned to ~7 GB and got
        // OOM-killed while GPU planning (ngl=99, CUDA) was fine. `--cache-ram
        // 0` disables the cache AND auto-disables idle-slot saving with it.
        // Do NOT use `--no-cache-idle-slots` instead — that flag may not exist
        // in the bundled b9351 build, and an unknown flag fails the spawn.
        let cache_ram_args = role_cache_ram_args(role, profile.total_ram_gb);
        match role {
            ModelRole::Chat if !cache_ram_args.is_empty() => {
                info!(
                    cache_ram_mib = %cache_ram_args[1],
                    total_ram_gb = profile.total_ram_gb,
                    "llama.cpp host-memory prefix cache enabled"
                );
            }
            ModelRole::Embed | ModelRole::Rerank => {
                info!(
                    role = ?role,
                    "llama.cpp host-memory prefix cache explicitly disabled \
                     (upstream default is ON since PR #16391 — OOM-incident guard)"
                );
            }
            _ => {}
        }
        args.extend(cache_ram_args);

        match role {
            ModelRole::Chat => {}
            ModelRole::Embed => {
                args.push("--embeddings".to_string());
            }
            ModelRole::Rerank => {
                // Refuse a GGUF without a reranker head: llama-server would
                // load it and score every document the same (mradermacher
                // Qwen3-Reranker conversions — no `cls.output.weight`).
                if let Err(defect) = crate::model::rerank_head::check_model_dir(model_dir) {
                    return Err(
                        crate::engine::adapter::EngineLoadError::InvalidModel(format!(
                            "'{model_id}' cannot be served as a reranker: {defect}. {}",
                            crate::model::rerank_head::repull_hint(model_id)
                        ))
                        .into(),
                    );
                }
                args.push("--reranking".to_string());
            }
        }

        // Pooled roles (embed / rerank): batch and context from `pooled_plan`;
        // `plan.runtime.ctx_size` already carries the resulting context.
        let cpu_only = matches!(profile.gpu_vendor, GpuVendor::None);
        let pooled = pooled_plan(
            role,
            cpu_only,
            crate::model::rerank_head::model_gguf_facts(model_dir).as_ref(),
        );
        args.extend(pooled.batch_args());
        if !cpu_only && pooled.gpu_ctx.is_some() {
            args.push("--ctx-size".to_string());
            args.push(plan.runtime.ctx_size.to_string());
            if let Some(slots) = pooled.gpu_parallel {
                args.push("--parallel".to_string());
                args.push(slots.to_string());
            }
        }
        if matches!(role, ModelRole::Embed | ModelRole::Rerank) {
            info!(
                role = ?role,
                batch = ?pooled.batch,
                ctx_size = plan.runtime.ctx_size,
                "llama.cpp pooled-role sizing"
            );
        }

        if let Some(mib) = plan.runtime.fit_target_mib {
            args.push("--fit-target".to_string());
            args.push(mib.to_string());
        }

        // Batch 2 §2.4 — `--flash-attn on`. Measured decode was ~67% of the
        // bandwidth ceiling without it (typical for llama.cpp without FA).
        // CUDA-only (see `flash_attn_args`'s doc for why): `active_variant`
        // was already resolved above for executable selection, so this is
        // free — no re-probe.
        args.extend(flash_attn_args(active_variant));

        // Batch 2 §2.4 — KV-cache quantisation, opt-in only. `q8_0` K/V
        // roughly halves the KV-cache VRAM footprint at a small (measured
        // upstream as negligible for q8_0) quality cost — worth it on
        // VRAM-tight boxes / long-context (16k+) workloads, but NOT a safe
        // default (changes generation output vs f16 KV, and interacts with
        // spec-dec acceptance rates we haven't characterised). Gate behind
        // `LMFORGE_KV_QUANT=q8_0`, read fresh at every spawn (cheap, and lets
        // an operator flip it without restarting the daemon).
        args.extend(kv_quant_args());

        let is_vlm = mmproj_path.is_some();
        if let Some(mmproj_path) = mmproj_path {
            info!(
                mmproj = %mmproj_path.display(),
                ctx_size = plan.runtime.ctx_size,
                "VLM mmproj sidecar detected — enabling multimodal mode"
            );
            args.push("--mmproj".to_string());
            args.push(mmproj_path.to_string_lossy().to_string());
            args.push("--ctx-size".to_string());
            args.push(plan.runtime.ctx_size.to_string());
        }

        // ── CPU-only memory containment ───────────────────────────────────────
        // Without an explicit context/parallelism cap, llama.cpp falls back to
        // the GGUF's full training context (up to 262144 tokens) across
        // n_parallel=4 auto slots, and `-fit` balloons the KV cache to several
        // GB — the dominant reason a small model can't co-reside with a second
        // one on a memory-tight box. Bound both on CPU so chat + embed fit
        // together; GPU / Apple paths keep the large default (VRAM headroom and
        // Metal paging make it safe and desirable there). Both are
        // env-overridable: LMFORGE_LLAMACPP_CTX and LMFORGE_LLAMACPP_PARALLEL.
        if cpu_only {
            let parallel = resolve_cpu_parallel();
            // plan_load already raised a pooled role's context so each of the
            // non-unified slots (explicit --parallel) holds one whole input.
            let ctx_size = plan.runtime.ctx_size;
            // VLM already emitted --ctx-size in the mmproj block above.
            if !is_vlm {
                args.push("--ctx-size".to_string());
                args.push(ctx_size.to_string());
            }
            args.push("--parallel".to_string());
            args.push(parallel.to_string());
            info!(
                ctx_size,
                parallel, "CPU-only: bounding context + parallel slots to contain KV cache"
            );
        }

        // ── Speculative decoding (S-2) ────────────────────────────────────────
        // The spec-dec plan was resolved by `plan_load` and threaded in via
        // `plan.spec`. The manager owns VRAM admission and may have downgraded
        // it to Off (insufficient headroom) before calling start. We just emit
        // the flags here. `spec_mode` is attached to `ActiveEngine` for
        // `/lf/status` (S-2.7) and the crash-fallback retry policy (S-2.8).
        let spec = &plan.spec;
        append_spec_args(&mut args, spec);
        if !matches!(spec.mode, SpecMode::Off) {
            info!(
                model_id = %model_id,
                spec_mode = ?spec.mode,
                draft_max = spec.draft_max,
                draft_min = spec.draft_min,
                draft_p_min = spec.draft_p_min,
                reason = %spec.reason,
                "Speculative-decoding enabled"
            );
        }
        let spec_mode = spec.mode;

        info!(
            executable = %executable.display(),
            active_variant = %active_variant,
            args = ?args,
            "Spawning llama-server"
        );

        // hidden_tokio: on Windows the engine must not pop a console window
        // (the daemon itself is windowless; a console child allocates one).
        let mut cmd = crate::util::subprocess::hidden_tokio(&executable);
        cmd.args(&args)
            .stdout(std::process::Stdio::from(stdout_file))
            // Pipe stderr through a tee task so we can scan for
            // speculative-decoding acceptance-rate samples (S-2.6) while
            // STILL writing every line to the per-model rotated log
            // (operator-visible logging is preserved unchanged).
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        // Variant tarballs ship cudart / cublas / cublasLt under
        // `<variant_dir>/lib/` and the binaries are patchelf'd with
        // RUNPATH=$ORIGIN/lib. RUNPATH is consulted AFTER LD_LIBRARY_PATH
        // by the dynamic loader, so a user with a stale system-wide
        // libcudart on LD_LIBRARY_PATH would shadow our bundled one.
        // Pre-pend our `lib/` so the bundled libs always win, while
        // preserving any existing LD_LIBRARY_PATH entries the user had.
        if let Some(parent) = executable.parent() {
            let bundled_lib = parent.join("lib");
            if bundled_lib.is_dir() {
                let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
                let new_val = if existing.is_empty() {
                    bundled_lib.to_string_lossy().into_owned()
                } else {
                    format!("{}:{}", bundled_lib.display(), existing)
                };
                cmd.env("LD_LIBRARY_PATH", new_val);
            }
        }

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "Failed to spawn llama-server at {}. \
                 Run `lmforge init` to (re-)install the bundled binary.",
                executable.display()
            )
        })?;

        // Wire up the stderr tee + spec observer. Doing this AFTER spawn
        // means a spawn failure short-circuits without leaving a half-
        // initialized observer dangling. `child.stderr.take()` is
        // `Option<ChildStderr>` and is `Some` here because we set
        // `Stdio::piped()` above.
        let observer = crate::engine::spec_observer::SpecObserver::new();
        // Decode-speed sentinel: flags the VRAM-spill signature (slow start,
        // big mid-lifetime speed-up). Only meaningful on GPU variants.
        let gpu_variant = !matches!(active_variant, crate::engine::variant::LlamaVariant::Cpu);
        let throughput = crate::engine::throughput::ThroughputObserver::new(model_id, gpu_variant);
        let mut stderr_drained = None;
        if let Some(stderr) = child.stderr.take() {
            let observer_clone = observer.clone();
            let model_id_owned = model_id.to_string();
            stderr_drained = Some(tokio::spawn(stderr_tee_task(
                stderr,
                stderr_file,
                observer_clone,
                throughput,
                model_id_owned,
            )));
        } else {
            // Should be unreachable given Stdio::piped() above, but if a
            // future tokio change ever returns None, fall through gracefully:
            // the engine still runs, just without per-request acceptance
            // telemetry. Surface a warn so it's grep-able.
            warn!(
                model_id = %model_id,
                "child.stderr was None after spawn — spec-dec telemetry disabled for this slot"
            );
        }

        Ok(ActiveEngine {
            process: child,
            model_id: model_id.to_string(),
            spec_observer: Some(observer),
            spec_mode,
            stderr_drained,
        })
    }

    async fn stop(&self, active_engine: &mut ActiveEngine) -> Result<()> {
        if let Some(pid) = active_engine.process.id() {
            info!(pid, model = %active_engine.model_id, "Sending SIGTERM to release llama-server mmap memory footprint");
            #[cfg(unix)]
            {
                use nix::sys::signal::{Signal, kill};
                use nix::unistd::Pid;
                let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
            }
            #[cfg(not(unix))]
            {
                let _ = active_engine.process.kill().await;
            }

            match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                active_engine.process.wait(),
            )
            .await
            {
                Ok(_) => debug!("llama-server universally flushed"),
                Err(_) => {
                    warn!("llama-server SIGTERM timed out forcing SIGKILL constraint");
                    let _ = active_engine.process.kill().await;
                }
            }
        }
        Ok(())
    }
}

/// Stream `llama-server` stderr through both the per-model rotated log
/// file (operator-visible logging — preserves the legacy behaviour) and
/// the [`SpecObserver`] (S-2.6 acceptance-rate parser).
///
/// Lifecycle: spawned at engine start, terminates naturally when the
/// child closes its stderr pipe (process exit or SIGKILL). Errors are
/// swallowed-with-warn — telemetry must never bring down the spawn path.
pub(crate) async fn stderr_tee_task(
    stderr: tokio::process::ChildStderr,
    sink_file: std::fs::File,
    observer: crate::engine::spec_observer::SpecObserver,
    throughput: crate::engine::throughput::ThroughputObserver,
    model_id: String,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut reader = BufReader::new(stderr).lines();
    let mut sink = tokio::fs::File::from_std(sink_file);

    loop {
        match reader.next_line().await {
            Ok(Some(line)) => {
                observer.record_line(&line);
                throughput.record_line(&line);
                if let Err(e) = sink.write_all(line.as_bytes()).await {
                    warn!(model_id, error = %e, "Failed to write stderr line to log file — tee task aborting");
                    break;
                }
                if sink.write_all(b"\n").await.is_err() {
                    break;
                }
            }
            Ok(None) => {
                debug!(model_id, "stderr tee task: child closed stderr (EOF)");
                break;
            }
            Err(e) => {
                warn!(model_id, error = %e, "stderr tee task: read error");
                break;
            }
        }
    }

    // Best-effort flush so the last few lines aren't held in the writer
    // buffer when the child exits abruptly.
    let _ = sink.flush().await;
}

/// The `llama-server` that `LMFORGE_LLAMACPP_BIN` names, if that file exists.
pub(crate) fn binary_override() -> Option<PathBuf> {
    let binary = PathBuf::from(std::env::var_os("LMFORGE_LLAMACPP_BIN")?);
    binary.is_file().then_some(binary)
}

/// Pick the absolute path to `llama-server` to spawn.
///
/// Resolution order (first hit wins):
///   1. `LMFORGE_LLAMACPP_BIN` env override — absolute path. Names the engine
///      in the container image; also useful for hacking on a locally-built `llama.cpp` without re-running `init`.
///   2. **Variant-aware layout** (v0.2.0+): `<variant_dir>/<basename>` when
///      `variant_dir` is `Some(...)`. Set by the runtime spawn path after
///      consulting [`crate::engine::variant::select`] — picks the
///      currently-active CUDA / Vulkan / CPU variant.
///   3. **Variant-aware Windows fallback**: `<variant_dir>/<basename>.exe`.
///   4. **Legacy flat layout**: `<data_dir>/engines/<basename>`. Where the
///      pre-v0.2.0 `installer::install_via_binary` flow staged its single
///      binary. Kept so older installs keep working until users re-run
///      `lmforge init`.
///   5. **Legacy Windows fallback**: `<data_dir>/engines/<basename>.exe`.
///   6. Bare `basename` — relies on PATH. Works for system-wide installs
///      (homebrew / apt / built-from-source).
///
/// Pure function — exposed for unit tests. The `variant_dir` parameter is
/// what makes this testable without standing up a hardware probe.
pub(crate) fn resolve_executable(
    basename: &str,
    data_dir: &Path,
    variant_dir: Option<&Path>,
) -> PathBuf {
    if let Some(binary) = binary_override() {
        return binary;
    }

    // Variant-aware layout — the v0.2.0 default.
    if let Some(vdir) = variant_dir {
        let candidate = vdir.join(basename);
        if candidate.is_file() {
            return candidate;
        }
        if cfg!(windows) && !basename.ends_with(".exe") {
            let win = vdir.join(format!("{basename}.exe"));
            if win.is_file() {
                return win;
            }
        }
    }

    // Legacy flat layout — pre-v0.2.0 installs that haven't migrated.
    let engines_dir = data_dir.join("engines");
    let primary = engines_dir.join(basename);
    if primary.is_file() {
        return primary;
    }
    if cfg!(windows) && !basename.ends_with(".exe") {
        let win = engines_dir.join(format!("{basename}.exe"));
        if win.is_file() {
            return win;
        }
    }

    // Last resort — PATH lookup. Spawn will fail with a clear error if missing.
    PathBuf::from(basename)
}

/// Find the best .gguf file in a model directory.
/// Picks the largest file (prefers full-weight over split shards).
/// Skips `mmproj-*.gguf` projector files — those are handled separately
/// by `find_mmproj_file` and must never be passed as `--model`.
pub(crate) fn find_gguf_file(model_dir: &Path) -> Option<std::path::PathBuf> {
    let entries = std::fs::read_dir(model_dir).ok()?;
    let mut gguf_files: Vec<(u64, std::path::PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|x| x.to_str()) != Some("gguf") {
                return None;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with("mmproj-") {
                return None;
            }
            let size = path.metadata().map(|m| m.len()).unwrap_or(0);
            Some((size, path))
        })
        .collect();

    // Largest file first — single-file models win over small split shards
    gguf_files.sort_by_key(|b| std::cmp::Reverse(b.0));
    gguf_files.into_iter().next().map(|(_, path)| path)
}

/// File size in GB for a model artifact. Returns 0.0 when stat fails so the
/// runtime planner falls through to CPU defaults instead of panicking.
fn file_size_gb(path: &Path) -> f32 {
    std::fs::metadata(path)
        .map(|m| m.len() as f32 / (1024.0 * 1024.0 * 1024.0))
        .unwrap_or(0.0)
}

/// Analytic VRAM footprint: weights (+ mmproj) + KV cache (closed-form from
/// GGUF geometry) + a compute-scratch constant + speculative-decoding overhead.
///
/// This is the cold-start *prior* the manager budgets with; the empirical
/// calibration cache corrects it after the first successful load.
#[allow(clippy::too_many_arguments)]
fn compute_footprint(
    model_dir: &Path,
    model_size_gb: f32,
    mmproj_size_gb: f32,
    runtime: &RuntimePlan,
    is_vlm: bool,
    gpu_vendor: GpuVendor,
    spec: &SpecResolved,
    pooled: &PooledPlan,
    facts: Option<&crate::model::gguf_inspect::RerankHeadInfo>,
) -> crate::hardware::vram::VramFootprint {
    use crate::hardware::vram::VramFootprint;
    const GIB: f32 = 1024.0 * 1024.0 * 1024.0;

    // Effective context: VLM, CPU and GPU pooled loads pass --ctx-size =
    // runtime.ctx_size. GPU chat leaves it to llama-server (trained context,
    // shrunk to fit VRAM), which no prior can know; LLAMACPP_DEFAULT_CTX is the
    // first-load guess and calibration replaces it with the measured total.
    let ctx = if is_vlm || gpu_vendor == GpuVendor::None || pooled.gpu_ctx.is_some() {
        runtime.ctx_size
    } else {
        LLAMACPP_DEFAULT_CTX
    };

    // BERT-style encoders (attention.causal = false) run without a KV cache.
    let encoder = facts.and_then(|f| f.causal_attention) == Some(false);
    let kv_gb = if encoder {
        0.0
    } else {
        crate::model::gguf_inspect::read_kv_geometry_for_model(model_dir)
            .map(|g| crate::model::gguf_inspect::kv_cache_bytes(&g, ctx as u64) as f32 / GIB)
            .unwrap_or(model_size_gb * 0.2)
    };

    let is_pooled = pooled.batch.is_some() || pooled.gpu_ctx.is_some();
    let discrete_gpu = matches!(
        gpu_vendor,
        GpuVendor::Nvidia | GpuVendor::Amd | GpuVendor::Intel
    );
    let scratch_gb = if is_pooled {
        pooled_scratch_gb(pooled.batch, facts, encoder)
    } else {
        SCRATCH_GB
    } + if discrete_gpu { GPU_CONTEXT_GB } else { 0.0 };

    let arch = crate::model::gguf_inspect::read_architecture_for_model(model_dir);
    let spec_gb = spec_overhead_gb(arch.as_deref(), model_size_gb, spec);

    VramFootprint {
        weights_gb: model_size_gb + mmproj_size_gb,
        kv_gb,
        scratch_gb,
        spec_gb,
        calibrated_total_gb: None,
    }
}

/// Compute-scratch prior for chat loads (llama-server's default 512 ubatch).
const SCRATCH_GB: f32 = 0.4;

/// Compute buffer of a pooled load. Decoders keep their LM head in the graph,
/// so llama.cpp reserves a `ubatch × vocab` f32 logits buffer — measured on
/// b9861/CUDA for Qwen3-Reranker-0.6B (vocab 151 669): 299 / 598 / 1201 MiB at
/// ubatch 512 / 1024 / 2048. Encoders have no LM head; bge-m3 measured 12.5 /
/// 56 / 320 MiB at 512 / 2048 / 8192, i.e. ~40 KiB per batch token.
fn pooled_scratch_gb(
    batch: Option<u32>,
    facts: Option<&crate::model::gguf_inspect::RerankHeadInfo>,
    encoder: bool,
) -> f32 {
    const GIB: f32 = 1024.0 * 1024.0 * 1024.0;
    const LLAMACPP_DEFAULT_UBATCH: u32 = 512;
    let ubatch = batch.unwrap_or(LLAMACPP_DEFAULT_UBATCH) as f32;
    if encoder {
        return (ubatch * 40.0 * 1024.0 / GIB).max(0.05);
    }
    let vocab = facts.and_then(|f| f.vocab_size).unwrap_or(152_000) as f32;
    ubatch * vocab * 4.0 / GIB + 0.05
}

/// Speculative-decoding VRAM overhead (GB). Zero when spec-dec is off.
///
/// MTP / nextn draft heads allocate a recurrent-state ("rs") cache plus a
/// dedicated draft context that empirically run on the order of the model's own
/// weights (Qwen3.5-4B-MTP: ~5 GB on top of a 2.5 GB model). This is a
/// conservative prior; the calibration cache corrects it after first load.
/// Tunable per-architecture in [`spec_overhead_multiplier`], or globally via
/// `LMFORGE_SPEC_OVERHEAD_GB` (absolute GB).
fn spec_overhead_gb(arch: Option<&str>, weights_gb: f32, spec: &SpecResolved) -> f32 {
    if spec.mode == SpecMode::Off {
        return 0.0;
    }
    if let Ok(s) = std::env::var("LMFORGE_SPEC_OVERHEAD_GB")
        && let Ok(v) = s.parse::<f32>()
    {
        return v.max(0.0);
    }
    const MIN_SPEC_GB: f32 = 2.0;
    let mult = arch.map(spec_overhead_multiplier).unwrap_or(1.5);
    (weights_gb * mult).max(MIN_SPEC_GB)
}

/// Pluggable per-architecture spec-dec overhead multiplier (× weights). Add a
/// branch when a new model family ships a draft/state cache with a different
/// footprint; everything else falls through to the conservative default.
fn spec_overhead_multiplier(arch: &str) -> f32 {
    let a = arch.to_ascii_lowercase();
    if a.contains("qwen3") {
        2.0 // measured: Qwen3 / Qwen3.5 MTP rs cache ≈ 2× weights
    } else {
        1.5
    }
}

/// VRAM-aware llama-server runtime parameters.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RuntimePlan {
    /// `-ngl` (number of GPU offload layers). 99 means "offload everything".
    pub ngl: u32,
    /// `--ctx-size` to pass when VLM/mmproj is active. For chat/embed/rerank
    /// without mmproj llama.cpp uses the GGUF metadata default and this value
    /// is ignored.
    pub ctx_size: u32,
    /// llama-server chooses the context: as much as the model was trained with,
    /// less when that does not fit. True for GPU chat.
    pub ctx_fitted: bool,
    /// `--fit-target`: GPU memory (MiB) to leave free while choosing it. Set by
    /// the pool to keep a memory limit; `None` = llama-server's default.
    pub fit_target_mib: Option<u32>,
    /// Free VRAM (GB) observed at planning time. Recorded for log telemetry.
    pub free_vram_gb: f32,
}

/// First-load KV prior for GPU chat, where `--ctx-size` is not passed. (b9861
/// actually uses the trained context, shrunk to fit free VRAM — unknowable up
/// front; the calibration cache replaces this with the measured total.)
const LLAMACPP_DEFAULT_CTX: u32 = 4096;

/// `LMFORGE_LLAMACPP_NGL` (0..=99), when set.
fn ngl_override() -> Option<u32> {
    std::env::var("LMFORGE_LLAMACPP_NGL")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .map(|n| n.min(99))
}

/// Compute `-ngl` and `--ctx-size` from the live VRAM budget and model size.
///
/// Operator escape hatches (always win when set):
///   * `LMFORGE_LLAMACPP_NGL` — integer 0..=99 layers to offload.
///   * `LMFORGE_LLAMACPP_CTX` — integer context size (CPU `--ctx-size` and VLM).
///
/// Fallback heuristic (in order):
///   * No GPU — ngl = 0, ctx = RAM-tiered (see `cpu_ctx_size`).
///   * Apple unified memory — ngl = 99 (Metal handles paging transparently);
///     ctx scaled by total RAM.
///   * Discrete GPU, model fits in `free - 1.0 GB` — ngl = 99 (full offload);
///     ctx scaled by post-load free VRAM.
///   * Discrete GPU with tight VRAM — ngl proportional to
///     `budget / model_size`; ctx falls back to 2048 or lower.
fn plan_runtime(
    gpu: GpuVendor,
    total_ram_gb: f32,
    free_vram_gb: f32,
    model_size_gb: f32,
    mmproj_size_gb: f32,
    is_vlm: bool,
) -> RuntimePlan {
    let ngl_override = ngl_override();
    let ctx_override = std::env::var("LMFORGE_LLAMACPP_CTX")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&n| n >= 512);

    let ngl = if let Some(n) = ngl_override {
        n
    } else {
        match gpu {
            GpuVendor::None => 0,
            GpuVendor::Apple => 99,
            // Vulkan-capable discrete + integrated GPUs all use the same
            // proportional-offload heuristic. Intel iGPUs share system RAM
            // (see hardware::vram::estimate_intel_vram), so `free_vram_gb`
            // is already a conservative shared-RAM-based number.
            GpuVendor::Nvidia | GpuVendor::Amd | GpuVendor::Intel => {
                // First pass: a flat 1.0 GB compute-scratch + KV headroom on
                // top of the weights. plan_load re-decides with the model's
                // own footprint once it is known (`discrete_ngl`).
                discrete_ngl(free_vram_gb, model_size_gb + mmproj_size_gb, 1.0)
            }
        }
    };

    let ctx_size = if let Some(n) = ctx_override {
        n
    } else if !is_vlm {
        // Non-VLM context. On CPU this *is* emitted as `--ctx-size` (see
        // `start()`) to bound the KV cache so a second model can co-reside; on
        // GPU it is telemetry only (llama.cpp uses the GGUF default, sized to
        // VRAM by `-fit`). Scaled by total RAM (2048/4096/8192 tiers).
        cpu_ctx_size(total_ram_gb)
    } else {
        // Estimate VRAM left after the model is loaded. Image tiles can
        // consume thousands of context tokens, so scale aggressively.
        let post_load_free = match gpu {
            GpuVendor::Apple => total_ram_gb * 0.5,
            GpuVendor::None => 0.0,
            _ => (free_vram_gb - model_size_gb - mmproj_size_gb).max(0.0),
        };
        if post_load_free >= 6.0 {
            8192
        } else if post_load_free >= 3.0 {
            4096
        } else if post_load_free >= 1.5 {
            2048
        } else {
            1024
        }
    };

    RuntimePlan {
        ngl,
        ctx_size,
        ctx_fitted: gpu != GpuVendor::None && !is_vlm,
        fit_target_mib: None,
        free_vram_gb,
    }
}

/// `-ngl` on a discrete GPU: full offload when the weights plus `headroom_gb`
/// (everything else the load allocates in VRAM) fit `free_vram_gb`, else a
/// proportional partial offload clamped to 1..=98 (never "all layers" when
/// they can't fit, never 0 when there is *some* budget).
fn discrete_ngl(free_vram_gb: f32, weights_gb: f32, headroom_gb: f32) -> u32 {
    let budget = (free_vram_gb - headroom_gb).max(0.0);
    if weights_gb <= 0.0 || budget <= 0.0 {
        0
    } else if weights_gb <= budget {
        99
    } else {
        let fraction = (budget / weights_gb).clamp(0.0, 1.0);
        ((fraction * 99.0).floor() as u32).clamp(1, 98)
    }
}

/// CUDA/Vulkan context a llama-server process allocates on the device before
/// any model tensor (~0.3 GB on b9861/CUDA). Part of the discrete-GPU
/// footprint so admission and the offload decision budget the same total.
const GPU_CONTEXT_GB: f32 = 0.3;

/// `--flash-attn on` argument pair (Batch 2 §2.4), gated to CUDA variants
/// only. `on` is the b9861 explicit-enable form (the flag also accepts
/// `off`/`auto` in that build).
///
/// CUDA-only by design: FA has only been measured/validated on cuda12/cuda13
/// here (the ~67%-of-bandwidth-ceiling finding that motivated this item was
/// a CUDA box). Vulkan/CPU builds may support the flag too, but we haven't
/// verified correctness or perf there, so `select()`'s Vulkan/Cpu variants
/// get an empty `Vec` — unchanged behaviour — until that's done.
pub(crate) fn flash_attn_args(variant: crate::engine::variant::LlamaVariant) -> Vec<String> {
    use crate::engine::variant::LlamaVariant;
    match variant {
        LlamaVariant::Cuda12 | LlamaVariant::Cuda13 => {
            vec!["--flash-attn".to_string(), "on".to_string()]
        }
        LlamaVariant::Vulkan | LlamaVariant::Cpu => Vec::new(),
    }
}

/// Environment variable that opts into KV-cache quantisation
/// (Batch 2 §2.4). Set to exactly `q8_0` to pass
/// `--cache-type-k q8_0 --cache-type-v q8_0` to llama-server. Any other
/// value (including unset) leaves the default (f16) KV cache untouched.
/// Read fresh at every spawn — no caching, no daemon restart needed to
/// flip it.
pub const LMFORGE_KV_QUANT_ENV: &str = "LMFORGE_KV_QUANT";

/// Resolve the `--cache-type-k/--cache-type-v` argument list from
/// [`LMFORGE_KV_QUANT_ENV`] (Batch 2 §2.4). Empty `Vec` — the default,
/// unchanged behaviour — unless the operator explicitly opted in with
/// `LMFORGE_KV_QUANT=q8_0`.
fn kv_quant_args() -> Vec<String> {
    match std::env::var(LMFORGE_KV_QUANT_ENV) {
        Ok(v) if v == "q8_0" => vec![
            "--cache-type-k".to_string(),
            "q8_0".to_string(),
            "--cache-type-v".to_string(),
            "q8_0".to_string(),
        ],
        _ => Vec::new(),
    }
}

/// Resolve the full `--cache-ram <value>` argument pair for a given
/// [`ModelRole`]. Pure and unit-tested so the P0 OOM-incident fix (embed and
/// rerank always get `--cache-ram 0`, never inheriting upstream's 8192 MiB
/// default) doesn't silently regress — see the call site in `start()` for the
/// full incident writeup.
///
/// Returns an empty `Vec` for `Chat` when the memory-tiered budget resolves to
/// `0` (no RAM info, or the operator set `LMFORGE_LLAMACPP_CACHE_RAM_MIB=0`) —
/// matching the pre-existing "omit the flag entirely" behaviour rather than
/// passing an explicit `0` for chat, which is a distinct, deliberate choice
/// only for Embed/Rerank.
pub(crate) fn role_cache_ram_args(role: ModelRole, total_ram_gb: f32) -> Vec<String> {
    match role {
        ModelRole::Embed | ModelRole::Rerank => {
            vec!["--cache-ram".to_string(), "0".to_string()]
        }
        ModelRole::Chat => {
            let cache_ram_mib = resolve_cache_ram_mib(total_ram_gb);
            if cache_ram_mib > 0 {
                vec!["--cache-ram".to_string(), cache_ram_mib.to_string()]
            } else {
                Vec::new()
            }
        }
    }
}

/// Compute the `--cache-ram` budget in MiB.
///
/// The prefix cache is a *per-chat-model* host-RAM reservation (a speed
/// optimization for prompt reuse, not correctness). On memory-tight hosts a flat
/// 25%-of-total budget is the dominant reason a small model balloons to several
/// GB RSS and a second model (e.g. an embedder) can no longer co-reside. So the
/// budget is **memory-tier aware** — generous on workstations, modest on the
/// 8–12 GB boxes we want to run chat + embed simultaneously:
///
/// Boundaries are set below the nominal sizes because the kernel reports less
/// than advertised (a "12 GB" VM shows ~11.6 GiB MemTotal, "16 GB" ~15.x):
///
/// | reported RAM | cap   | nominal class | budget                   |
/// |--------------|-------|---------------|--------------------------|
/// | >= 30 GiB    | 4 GiB | 32 GB+        | full benefit             |
/// | >= 15 GiB    | 2 GiB | 16 GB         | 0.20 * total, capped     |
/// | >= 10 GiB    | 1 GiB | 12 GB         | leaves room for 2 models |
/// | <  10 GiB    | 512 M | 8 GB          | minimal, co-load first   |
///
/// Budget = `min(0.20 * total_ram * 1024, tier_cap)`.
///
/// Overrides (always win):
///   * `LMFORGE_LLAMACPP_CACHE_RAM_MIB=<n>` — exact MiB budget; `0` disables.
///
/// Returns `0` when caching should be disabled (no RAM info, or operator set to 0).
pub(crate) fn resolve_cache_ram_mib(total_ram_gb: f32) -> u32 {
    if let Ok(s) = std::env::var("LMFORGE_LLAMACPP_CACHE_RAM_MIB")
        && let Ok(n) = s.parse::<u32>()
    {
        return n;
    }
    if total_ram_gb <= 0.0 || !total_ram_gb.is_finite() {
        return 0;
    }
    let tier_cap_mib = if total_ram_gb >= 30.0 {
        4096
    } else if total_ram_gb >= 15.0 {
        2048
    } else if total_ram_gb >= 10.0 {
        1024
    } else {
        512
    };
    let budget_mib = (total_ram_gb * 1024.0 * 0.20) as u32;
    budget_mib.min(tier_cap_mib)
}

/// Non-VLM context window (`--ctx-size`) scaled to total system RAM.
///
/// The KV cache grows with context, so memory-tight hosts get a smaller window
/// (keeping room for a co-resident model) while roomy hosts get headroom:
/// `>=30 GiB → 8192`, `>=10 GiB → 4096`, `>0 → 2048`, unknown → 4096. Operator
/// override `LMFORGE_LLAMACPP_CTX` wins upstream in `plan_runtime`.
fn cpu_ctx_size(total_ram_gb: f32) -> u32 {
    if total_ram_gb >= 30.0 {
        8192
    } else if total_ram_gb >= 10.0 {
        4096
    } else if total_ram_gb > 0.0 {
        2048
    } else {
        4096
    }
}

/// Number of parallel decode slots (`--parallel`) for CPU-only hosts.
///
/// llama.cpp auto-picks 4, and each slot gets its own full-context KV cache —
/// on CPU that quadruples the KV footprint for no real throughput gain (CPU
/// inference is compute-bound, not slot-bound). Default to a single slot so a
/// chat model leaves room for a co-resident embedder. Operator override:
/// `LMFORGE_LLAMACPP_PARALLEL=<n>` (clamped to 1..=16).
pub(crate) fn resolve_cpu_parallel() -> u32 {
    std::env::var("LMFORGE_LLAMACPP_PARALLEL")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .map(|n| n.clamp(1, 16))
        .unwrap_or(1)
}

/// Env override for the pooled-role (Embed/Rerank) batch: the token budget
/// one embedding input or one rerank query+document pair may occupy.
pub const LMFORGE_LLAMACPP_POOLING_BATCH_ENV: &str = "LMFORGE_LLAMACPP_POOLING_BATCH";

/// Default pooled-role batch. Matches llama.cpp's own logical `n_batch`
/// default; measured on b9861 (Metal) the Qwen3-Reranker-0.6B compute buffer
/// grows 338 MiB → 1.2 GiB from ubatch 512 → 2048, bge-reranker-v2-m3 16 → 57 MiB.
const DEFAULT_POOLING_BATCH: u32 = 2048;

/// Slots llama-server picks when `--parallel` is not passed (`-np auto`).
const LLAMACPP_AUTO_SLOTS: u32 = 4;

/// The `-b/-ub` value for pooled roles: the override (clamped to
/// 256..=32768) or [`DEFAULT_POOLING_BATCH`], capped at the model's trained
/// context (jina-reranker-v2: 1024). `/v1/rerank` truncates documents to this
/// same window, so both sides must call this one function.
pub fn pooling_window(model_ctx_train: Option<u64>) -> u32 {
    let requested = std::env::var(LMFORGE_LLAMACPP_POOLING_BATCH_ENV)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .map(|n| n.clamp(256, 32768))
        .unwrap_or(DEFAULT_POOLING_BATCH);
    match model_ctx_train {
        Some(n) if n > 0 => requested.min(u32::try_from(n).unwrap_or(u32::MAX)),
        _ => requested,
    }
}

/// Env override for the GPU embedding context (tokens). Default 8192, capped
/// at the model's trained context.
pub const LMFORGE_LLAMACPP_EMBED_CTX_ENV: &str = "LMFORGE_LLAMACPP_EMBED_CTX";

/// Default GPU context for embedding models — OpenAI's own embedding input
/// limit is 8191 tokens. Measured on b9861/CUDA, Qwen3-Embedding-0.6B at its
/// trained 32768 takes 4.7 GB (3.5 GB KV); at 8192 it takes 2.0 GB.
const DEFAULT_EMBED_CTX: u32 = 8192;

/// llama.cpp `LLAMA_POOLING_TYPE_LAST`: the only pooled mode whose inputs
/// llama-server can split across micro-batches (causal attention + KV).
const POOLING_TYPE_LAST: u64 = 3;

/// Batch and context for an embed / rerank load. Empty for chat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PooledPlan {
    /// `--batch-size`/`--ubatch-size`: set when a whole input must fit one
    /// micro-batch (rerank always; embedders whose pooling isn't LAST).
    pub batch: Option<u32>,
    /// GPU `--ctx-size` (unset on CPU, where `cpu_ctx_for_role` applies).
    pub gpu_ctx: Option<u32>,
    /// GPU `--parallel`, when the context is split into fixed slots.
    pub gpu_parallel: Option<u32>,
}

impl PooledPlan {
    fn batch_args(&self) -> Vec<String> {
        match self.batch {
            Some(b) => vec![
                "--batch-size".to_string(),
                b.to_string(),
                "--ubatch-size".to_string(),
                b.to_string(),
            ],
            None => Vec::new(),
        }
    }
}

/// Size a pooled load from the GGUF's facts.
///
/// * **Rerank** — RANK pooling never splits an input, so the pair must fit one
///   micro-batch: batch = [`pooling_window`]. On GPU the context is exactly one
///   window per slot (`window × 4`, 4 slots): more is unusable, and leaving it
///   to llama-server sizes the KV cache to the trained context
///   (Qwen3-Reranker-0.6B: 4480 → 896 MiB).
/// * **Embed** — last-token-pooled embedders (Qwen3-Embedding) split long
///   inputs across micro-batches, so they keep llama-server's default batch: a
///   2048 batch only adds `batch × vocab × 4 B` of logits buffer (+1 GB,
///   measured). Mean/CLS-pooled encoders (bge-m3, nomic) can't split and get
///   batch = window (inputs up to 2048 tokens by default; the batch also caps
///   llama-server's ~`batch × vocab × 4 B` pinned host buffer). On GPU the
///   context is capped at
///   `LMFORGE_LLAMACPP_EMBED_CTX` (default 8192, ≤ trained context), unified
///   across slots, so one input may still use all of it.
/// * Bit-equal on CPU and GPU except the context, which on CPU stays the
///   RAM-tiered plan raised by [`cpu_ctx_for_role`].
pub(crate) fn pooled_plan(
    role: ModelRole,
    cpu_only: bool,
    facts: Option<&crate::model::gguf_inspect::RerankHeadInfo>,
) -> PooledPlan {
    let ctx_train = facts.and_then(|f| f.context_length);
    match role {
        ModelRole::Chat => PooledPlan::default(),
        ModelRole::Rerank => {
            let window = pooling_window(ctx_train);
            PooledPlan {
                batch: Some(window),
                gpu_ctx: (!cpu_only).then_some(window * LLAMACPP_AUTO_SLOTS),
                gpu_parallel: (!cpu_only).then_some(LLAMACPP_AUTO_SLOTS),
            }
        }
        ModelRole::Embed => {
            let splittable = facts.and_then(|f| f.pooling_type) == Some(POOLING_TYPE_LAST);
            // Not the whole context: llama-server holds a pinned host buffer of
            // ~`ubatch × vocab × 4 B` while it runs an unsplittable input, so a
            // batch is also a host-RAM ceiling (bge-m3, vocab 250k: 1 MiB per
            // input token — an 8192 batch let a 6k-token input take 6 GB and
            // get OOM-killed on a 16 GB box; measured b9861/CUDA).
            let batch = (!splittable).then(|| pooling_window(ctx_train));
            let gpu_ctx = (!cpu_only).then(|| embed_ctx(ctx_train).max(batch.unwrap_or(0)));
            PooledPlan {
                batch,
                gpu_ctx,
                gpu_parallel: None,
            }
        }
    }
}

/// GPU embedding context: the override (clamped 512..=262144) or
/// [`DEFAULT_EMBED_CTX`], capped at the trained context.
fn embed_ctx(ctx_train: Option<u64>) -> u32 {
    let requested = std::env::var(LMFORGE_LLAMACPP_EMBED_CTX_ENV)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .map(|n| n.clamp(512, 262_144))
        .unwrap_or(DEFAULT_EMBED_CTX);
    match ctx_train {
        Some(n) if n > 0 => requested.min(u32::try_from(n).unwrap_or(u32::MAX)),
        _ => requested,
    }
}

/// CPU `--ctx-size` for a role: the planned (RAM-tiered or overridden)
/// context, raised so each of the `parallel` non-unified slots holds at
/// least one pooled window. Chat (no window) keeps the plan unchanged.
pub(crate) fn cpu_ctx_for_role(
    planned_ctx: u32,
    pooling_window: Option<u32>,
    parallel: u32,
) -> u32 {
    match pooling_window {
        Some(w) => planned_ctx.max(w.saturating_mul(parallel.max(1))),
        None => planned_ctx,
    }
}

/// Look up the model's `capabilities.mtp` flag from the on-disk index.
/// Returns `None` when the index is missing, unreadable, or the entry
/// lacks an MTP capability (e.g. pulled with a pre-v0.2.0 binary). The
/// resolver treats `None` as "unknown" and falls back to spec-dec OFF.
fn load_model_mtp(data_dir: &Path, models_dir: &Path, model_id: &str) -> Option<bool> {
    let index = crate::model::index::ModelIndex::load(data_dir, models_dir).ok()?;
    let entry = index.get(model_id)?;
    entry.capabilities.mtp
}

fn load_model_hf_repo(data_dir: &Path, models_dir: &Path, model_id: &str) -> Option<String> {
    let index = crate::model::index::ModelIndex::load(data_dir, models_dir).ok()?;
    index.get(model_id)?.hf_repo.clone()
}

/// Load the `[speculative]` block from the daemon's config.toml. Falls
/// back to defaults when the file is missing or unparseable — startup
/// must not abort over a config typo. The full config is *not* cached
/// because launches are infrequent and the cost is negligible.
fn load_speculative_config(config_path: Option<&Path>) -> SpeculativeConfig {
    let Some(Ok(content)) = config_path.map(std::fs::read_to_string) else {
        return SpeculativeConfig::default();
    };
    // Parse into the partial-permissive shape used by `LmForgeConfig` —
    // a missing `[speculative]` table falls back to defaults via serde.
    #[derive(serde::Deserialize, Default)]
    struct PartialConfig {
        #[serde(default)]
        speculative: SpeculativeConfig,
    }
    toml::from_str::<PartialConfig>(&content)
        .map(|p| p.speculative)
        .unwrap_or_default()
}

/// Translate a resolved spec-dec plan into `llama-server` flags. The
/// flag names match the b9351 release; if upstream renames them we'll
/// see test failures on the first dispatch and bump the names here.
///
/// **Critical**: `llama-server` requires BOTH a `--spec-type` flag (which
/// selects the implementation: `draft-mtp` / `draft-simple` / `ngram-*`)
/// AND the per-flag `--spec-draft-*` knobs. Without `--spec-type`, the
/// server defaults to `none` and silently ignores every other spec-* flag.
/// Caught live during S-2 verification: the first MTP run produced
/// `common_speculative_init: no implementations specified for speculative
/// decoding` despite all the right `--spec-draft-*` flags being present.
pub(crate) fn append_spec_args(args: &mut Vec<String>, spec: &SpecResolved) {
    match spec.mode {
        SpecMode::Off => {}
        SpecMode::Mtp => {
            // MTP uses the model's own next-token prediction head — no
            // draft-model file. Upstream's enum value is `draft-mtp`
            // (despite the "draft" prefix it's a sidecar-free path).
            args.push("--spec-type".to_string());
            args.push("draft-mtp".to_string());
            args.push("--spec-draft-n-max".to_string());
            args.push(spec.draft_max.to_string());
            args.push("--spec-draft-n-min".to_string());
            args.push(spec.draft_min.to_string());
            args.push("--spec-draft-p-min".to_string());
            args.push(format!("{:.3}", spec.draft_p_min));
        }
        SpecMode::DraftModel => {
            // Generic draft-model speculation. EAGLE-3 (`draft-eagle3`)
            // is a separate mode tied to specific model architectures;
            // we'd need a per-pair `spec_type` field in `draft_pairs.toml`
            // to opt into it. For S-2 we only support classic draft-model.
            args.push("--spec-type".to_string());
            args.push("draft-simple".to_string());
            if let Some(path) = spec.draft_model_path.as_deref() {
                args.push("--spec-draft-model".to_string());
                args.push(path.to_string());
            }
            args.push("--spec-draft-n-max".to_string());
            args.push(spec.draft_max.to_string());
            args.push("--spec-draft-n-min".to_string());
            args.push(spec.draft_min.to_string());
            args.push("--spec-draft-p-min".to_string());
            args.push(format!("{:.3}", spec.draft_p_min));
            args.push("--spec-draft-ngl".to_string());
            args.push(spec.draft_gpu_layers.to_string());
        }
        SpecMode::Auto => unreachable!(
            "SpecResolved::mode is never Auto post-resolve — resolver normalises to Off/Mtp/DraftModel"
        ),
    }
}

/// Find the multimodal projector sidecar (`mmproj-*.gguf`) in the model dir.
/// llama.cpp loads this via `--mmproj` to enable image input on VLMs.
fn find_mmproj_file(model_dir: &Path) -> Option<std::path::PathBuf> {
    let mut matches: Vec<std::path::PathBuf> = std::fs::read_dir(model_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("mmproj-") && n.ends_with(".gguf"))
                    .unwrap_or(false)
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Spec-dec config ──────────────────────────────────────────────────

    #[test]
    fn speculative_settings_come_from_the_loaded_config_not_the_data_dir() {
        let data_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let config_path = config_dir.path().join("config.toml");
        std::fs::write(&config_path, "[speculative]\nmode = \"off\"\n").unwrap();
        // A stray file in the data dir must not be picked up.
        std::fs::write(
            data_dir.path().join("config.toml"),
            "[speculative]\nmode = \"mtp\"\n",
        )
        .unwrap();

        let engine = crate::engine::EngineConfig {
            id: "llamacpp".to_string(),
            ..Default::default()
        };
        let adapter = crate::engine::EngineRegistry::create_adapter(&engine, config_path).unwrap();
        let plan = adapter.plan_load(
            "test-chat",
            data_dir.path(),
            data_dir.path(),
            ModelRole::Chat,
            0,
            0.0,
        );
        assert_eq!(plan.spec.mode, SpecMode::Off);
        assert_eq!(plan.spec.reason, "spec-dec disabled by config");
    }

    // ── Spec-dec args ────────────────────────────────────────────────────

    #[test]
    fn append_spec_args_off_emits_nothing() {
        let mut args: Vec<String> = vec!["--model".into(), "/m".into()];
        append_spec_args(&mut args, &SpecResolved::off("test"));
        assert_eq!(args, vec!["--model".to_string(), "/m".to_string()]);
    }

    #[test]
    fn append_spec_args_mtp_emits_three_flags_no_draft_model() {
        let mut args: Vec<String> = Vec::new();
        let spec = SpecResolved {
            mode: SpecMode::Mtp,
            draft_max: 16,
            draft_min: 0,
            draft_p_min: 0.75,
            draft_model_path: None,
            draft_gpu_layers: -1,
            reason: "auto → MTP".into(),
        };
        append_spec_args(&mut args, &spec);
        assert_eq!(
            args,
            vec![
                "--spec-type".to_string(),
                "draft-mtp".to_string(),
                "--spec-draft-n-max".to_string(),
                "16".to_string(),
                "--spec-draft-n-min".to_string(),
                "0".to_string(),
                "--spec-draft-p-min".to_string(),
                "0.750".to_string(),
            ]
        );
        assert!(
            !args.iter().any(|a| a == "--spec-draft-model"),
            "MTP must not emit --spec-draft-model"
        );
    }

    #[test]
    fn append_spec_args_draft_model_emits_path_and_ngl() {
        let mut args: Vec<String> = Vec::new();
        let spec = SpecResolved {
            mode: SpecMode::DraftModel,
            draft_max: 8,
            draft_min: 0,
            draft_p_min: 0.6,
            draft_model_path: Some("/m/draft.gguf".into()),
            draft_gpu_layers: 99,
            reason: "draft-model".into(),
        };
        append_spec_args(&mut args, &spec);
        // The --spec-type flag must be present and set to draft-simple.
        let type_idx = args.iter().position(|a| a == "--spec-type").unwrap();
        assert_eq!(args[type_idx + 1], "draft-simple");
        assert!(args.iter().any(|a| a == "--spec-draft-model"));
        assert!(args.iter().any(|a| a == "/m/draft.gguf"));
        assert!(args.iter().any(|a| a == "--spec-draft-ngl"));
        assert!(args.iter().any(|a| a == "99"));
    }

    #[test]
    fn append_spec_args_mtp_emits_spec_type_draft_mtp() {
        // Regression: MTP MUST emit `--spec-type draft-mtp` or
        // llama-server silently disables spec-dec with the message
        // "common_speculative_init: no implementations specified".
        // Discovered live with a real qwen3.5-4B run that decoded fine
        // but never emitted a `draft acceptance rate` line.
        let mut args: Vec<String> = Vec::new();
        let spec = SpecResolved {
            mode: SpecMode::Mtp,
            draft_max: 16,
            draft_min: 0,
            draft_p_min: 0.75,
            draft_model_path: None,
            draft_gpu_layers: -1,
            reason: "regression-guard".into(),
        };
        append_spec_args(&mut args, &spec);
        let type_idx = args
            .iter()
            .position(|a| a == "--spec-type")
            .expect("--spec-type missing — MTP would silently no-op");
        assert_eq!(args[type_idx + 1], "draft-mtp");
    }

    #[test]
    fn append_spec_args_moe_mtp_clamped_draft_max() {
        // SpecResolved is already post-clamp; verify the value is emitted as-is.
        let mut args: Vec<String> = Vec::new();
        let spec = SpecResolved {
            mode: SpecMode::Mtp,
            draft_max: 4,
            draft_min: 0,
            draft_p_min: 0.75,
            draft_model_path: None,
            draft_gpu_layers: -1,
            reason: "MoE-conservative".into(),
        };
        append_spec_args(&mut args, &spec);
        let max_idx = args.iter().position(|a| a == "--spec-draft-n-max").unwrap();
        assert_eq!(args[max_idx + 1], "4");
    }

    // ── S-2.9: byte-identical-output property tests ──────────────────────
    //
    // The contract: spec-dec is **lossless** by construction in llama.cpp —
    // for greedy decoding (temperature=0, same seed, same prompt), output
    // tokens must be byte-identical regardless of mode=mtp vs mode=off.
    // True end-to-end byte-equality requires running a real `llama-server`
    // against a real model, which is e2e territory. At the unit-level we
    // assert two **structural invariants** that, taken together, prove
    // lmforge cannot accidentally break the upstream guarantee:
    //
    //   1. Toggling spec on never *removes* an args entry that was present
    //      with spec off — only adds `--spec-draft-*` flags. Anything that
    //      WOULD remove a flag (e.g. accidentally dropping `--seed`) would
    //      cause llama-server to draw a different sampler chain → different
    //      output tokens.
    //
    //   2. The spec-dec block is *local*: every flag added by mode=Mtp /
    //      mode=DraftModel starts with `--spec-`. No sampler/seed/context
    //      knobs are touched. This rules out the "I added a temp tweak in
    //      the Mtp branch" footgun.

    /// Test fixture: a maximally-decorated SpecResolved for either mode.
    /// Choosing values that are clearly distinguishable so a regression
    /// (e.g. "draft_max accidentally written into the wrong arg") shows
    /// up loudly.
    fn fixture_resolved(mode: SpecMode) -> SpecResolved {
        SpecResolved {
            mode,
            draft_max: 16,
            draft_min: 1,
            draft_p_min: 0.75,
            draft_model_path: Some("/models/draft.gguf".to_string()),
            draft_gpu_layers: 99,
            reason: "fixture".into(),
        }
    }

    #[test]
    fn spec_args_are_purely_additive_off_is_prefix_of_mtp() {
        // Same baseline args list. Off appends nothing, Mtp appends a
        // contiguous block. Neither modifies the existing baseline.
        let baseline = vec![
            "--model".to_string(),
            "/m.gguf".to_string(),
            "--port".to_string(),
            "11434".to_string(),
            "--seed".to_string(),
            "42".to_string(),
            "--temp".to_string(),
            "0.0".to_string(),
        ];

        let mut off = baseline.clone();
        append_spec_args(&mut off, &fixture_resolved(SpecMode::Off));
        assert_eq!(off, baseline, "mode=Off must NOT touch baseline args");

        let mut mtp = baseline.clone();
        append_spec_args(&mut mtp, &fixture_resolved(SpecMode::Mtp));
        assert!(
            mtp.starts_with(&baseline),
            "mode=Mtp must preserve the baseline as a prefix — \
             modifying baseline would break sampler determinism"
        );
        assert!(
            mtp.len() > baseline.len(),
            "mode=Mtp must add at least one --spec-* flag"
        );

        let mut draft = baseline.clone();
        append_spec_args(&mut draft, &fixture_resolved(SpecMode::DraftModel));
        assert!(draft.starts_with(&baseline));
        assert!(draft.len() > baseline.len());
    }

    #[test]
    fn spec_args_block_is_local_only_spec_flags_emitted() {
        // Mtp branch: every emitted flag must start with `--spec-`.
        let mut args: Vec<String> = Vec::new();
        append_spec_args(&mut args, &fixture_resolved(SpecMode::Mtp));
        for arg in args.iter().filter(|a| a.starts_with("--")) {
            assert!(
                arg.starts_with("--spec-"),
                "mode=Mtp leaked non-spec flag: {arg}. \
                 Adding seed/temp/sampler knobs here breaks the byte-identity guarantee."
            );
        }

        // Same for DraftModel.
        let mut args: Vec<String> = Vec::new();
        append_spec_args(&mut args, &fixture_resolved(SpecMode::DraftModel));
        for arg in args.iter().filter(|a| a.starts_with("--")) {
            assert!(
                arg.starts_with("--spec-"),
                "mode=DraftModel leaked non-spec flag: {arg}"
            );
        }
    }

    #[test]
    fn spec_args_diff_off_vs_mtp_is_exactly_the_spec_block() {
        // Stronger invariant: the symmetric difference between off-args
        // and mtp-args must be EXACTLY the spec-dec block — i.e. the
        // first len(off) entries of mtp equal off, and every subsequent
        // entry is part of the --spec-* block.
        let baseline = vec![
            "--model".to_string(),
            "/m.gguf".to_string(),
            "-ngl".to_string(),
            "99".to_string(),
        ];

        let mut off = baseline.clone();
        append_spec_args(&mut off, &fixture_resolved(SpecMode::Off));

        let mut mtp = baseline.clone();
        append_spec_args(&mut mtp, &fixture_resolved(SpecMode::Mtp));

        // Off ≡ baseline.
        assert_eq!(off, baseline);

        // mtp[..baseline.len()] ≡ baseline.
        let (mtp_prefix, mtp_suffix) = mtp.split_at(baseline.len());
        assert_eq!(mtp_prefix, baseline.as_slice());

        // mtp_suffix is non-empty AND every flag in it is `--spec-*`.
        assert!(!mtp_suffix.is_empty());
        let suffix_flags: Vec<_> = mtp_suffix.iter().filter(|a| a.starts_with("--")).collect();
        assert!(!suffix_flags.is_empty());
        for f in suffix_flags {
            assert!(
                f.starts_with("--spec-"),
                "non-spec flag in mtp diff block: {f}"
            );
        }
    }

    #[test]
    fn spec_args_property_random_resolved_states_preserve_baseline() {
        // Pseudo-property test (no proptest dep — drive a deterministic
        // grid of resolved states and assert the contract holds for ALL
        // of them). Covers the "did someone add a special-case branch
        // that mutates baseline for unusual draft_max values?" footgun.
        let baseline = vec![
            "--model".to_string(),
            "/m.gguf".to_string(),
            "--seed".to_string(),
            "1".to_string(),
        ];

        let modes = [SpecMode::Off, SpecMode::Mtp, SpecMode::DraftModel];
        let draft_maxes = [0u32, 1, 4, 16, 64, u32::MAX];
        let draft_mins = [0u32, 1, 8];
        let p_mins = [0.0_f32, 0.5, 0.95, 1.0];
        let ngls = [-1_i32, 0, 32, 99];
        let paths = [None, Some("/d.gguf".to_string())];

        for &mode in &modes {
            for &draft_max in &draft_maxes {
                for &draft_min in &draft_mins {
                    for &draft_p_min in &p_mins {
                        for &draft_gpu_layers in &ngls {
                            for path in &paths {
                                if matches!(mode, SpecMode::DraftModel) && path.is_none() {
                                    // DraftModel without a path is a
                                    // legal state (resolver short-circuits
                                    // it to Off upstream); the args path
                                    // emits no --spec-draft-model flag,
                                    // which is what we want here.
                                }
                                let spec = SpecResolved {
                                    mode,
                                    draft_max,
                                    draft_min,
                                    draft_p_min,
                                    draft_model_path: path.clone(),
                                    draft_gpu_layers,
                                    reason: "prop".into(),
                                };
                                let mut args = baseline.clone();
                                append_spec_args(&mut args, &spec);
                                assert!(
                                    args.starts_with(&baseline),
                                    "mode={mode:?} draft_max={draft_max} \
                                     mutated baseline — broke spec-dec byte-identity contract"
                                );
                                // No accidental long-flag leakage.
                                for arg in args[baseline.len()..]
                                    .iter()
                                    .filter(|a| a.starts_with("--"))
                                {
                                    assert!(
                                        arg.starts_with("--spec-"),
                                        "mode={mode:?} leaked non-spec flag: {arg}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_find_gguf_no_files() {
        let dir = std::env::temp_dir().join("lmforge_test_empty");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(find_gguf_file(&dir).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_find_gguf_picks_largest() {
        let dir = std::env::temp_dir().join("lmforge_test_gguf");
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(dir.join("model-small.gguf"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.join("model-large.gguf"), vec![0u8; 500]).unwrap();

        let result = find_gguf_file(&dir).unwrap();
        assert_eq!(result.file_name().unwrap(), "model-large.gguf");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_find_gguf_skips_mmproj_for_main_weights() {
        // VLM scenario: main weights + mmproj sidecar in the same dir.
        // find_gguf_file must NEVER return the mmproj file (would break llama-server).
        let dir = std::env::temp_dir().join("lmforge_test_gguf_vlm_main");
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("Qwen2.5-VL-7B-Instruct-Q4_K_M.gguf"),
            vec![0u8; 100],
        )
        .unwrap();
        // mmproj is intentionally LARGER than weights to confirm it's skipped
        // even when it would win the largest-file selection.
        std::fs::write(
            dir.join("mmproj-Qwen2.5-VL-7B-Instruct-f16.gguf"),
            vec![0u8; 5000],
        )
        .unwrap();

        let result = find_gguf_file(&dir).unwrap();
        assert_eq!(
            result.file_name().unwrap(),
            "Qwen2.5-VL-7B-Instruct-Q4_K_M.gguf",
            "find_gguf_file must skip mmproj sidecars"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_find_mmproj_file_finds_sidecar() {
        let dir = std::env::temp_dir().join("lmforge_test_find_mmproj");
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(dir.join("Qwen2.5-VL-3B-Instruct-Q4_K_M.gguf"), b"weights").unwrap();
        std::fs::write(dir.join("mmproj-Qwen2.5-VL-3B-Instruct-f16.gguf"), b"proj").unwrap();

        let result = find_mmproj_file(&dir).unwrap();
        assert_eq!(
            result.file_name().unwrap(),
            "mmproj-Qwen2.5-VL-3B-Instruct-f16.gguf"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_find_mmproj_file_none_for_chat_only_model() {
        let dir = std::env::temp_dir().join("lmforge_test_no_mmproj");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Qwen3-8B-Q4_K_M.gguf"), b"weights").unwrap();

        assert!(find_mmproj_file(&dir).is_none());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    // ── plan_runtime ──────────────────────────────────────────────────────
    //
    // All plan_runtime tests share a single mutex because they all read (and
    // some write) `LMFORGE_LLAMACPP_NGL` / `LMFORGE_LLAMACPP_CTX`. Cargo runs
    // unit tests in parallel by default; without serialisation the env-var
    // overrides from one test would bleed into another.

    use std::sync::Mutex;
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn clear_overrides() {
        // SAFETY: process-global env mutation, gated by `ENV_LOCK`.
        unsafe {
            std::env::remove_var("LMFORGE_LLAMACPP_NGL");
            std::env::remove_var("LMFORGE_LLAMACPP_CTX");
        }
    }

    #[test]
    fn plan_no_gpu_returns_zero_ngl() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_overrides();
        let p = plan_runtime(GpuVendor::None, 16.0, 0.0, 4.0, 0.0, false);
        assert_eq!(p.ngl, 0);
    }

    #[test]
    fn plan_apple_unified_full_offload() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_overrides();
        let p = plan_runtime(GpuVendor::Apple, 36.0, 0.0, 8.0, 0.0, false);
        assert_eq!(p.ngl, 99);
    }

    #[test]
    fn plan_nvidia_fits_full_offload() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_overrides();
        let p = plan_runtime(GpuVendor::Nvidia, 32.0, 16.0, 5.0, 0.0, false);
        assert_eq!(p.ngl, 99);
    }

    #[test]
    fn plan_nvidia_partial_offload_when_tight() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_overrides();
        // RTX 3060 4 GB: 3.5 free, 5 GB model → must spill.
        let p = plan_runtime(GpuVendor::Nvidia, 32.0, 3.5, 5.0, 0.0, false);
        assert!((1..=98).contains(&p.ngl), "got ngl={}", p.ngl);
    }

    #[test]
    fn plan_nvidia_zero_when_no_budget() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_overrides();
        let p = plan_runtime(GpuVendor::Nvidia, 32.0, 0.5, 5.0, 0.0, false);
        assert_eq!(p.ngl, 0);
    }

    #[test]
    fn plan_vlm_ctx_scales_with_post_load_free() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_overrides();

        // 16 GB free, 4 GB model + 0.5 GB mmproj → 11.5 GB after load → 8192.
        let p = plan_runtime(GpuVendor::Nvidia, 32.0, 16.0, 4.0, 0.5, true);
        assert_eq!(p.ctx_size, 8192);

        // 4 GB free, 2.4 GB model + 0.6 GB mmproj → 1.0 GB → 1024.
        let p = plan_runtime(GpuVendor::Nvidia, 16.0, 4.0, 2.4, 0.6, true);
        assert_eq!(p.ctx_size, 1024);

        // 6.5 GB free, 2.4 GB + 0.6 GB → 3.5 GB after → 4096.
        let p = plan_runtime(GpuVendor::Nvidia, 16.0, 6.5, 2.4, 0.6, true);
        assert_eq!(p.ctx_size, 4096);
    }

    // ── resolve_cache_ram_mib ────────────────────────────────────────────────

    fn clear_cache_ram_override() {
        // SAFETY: process-global env mutation, gated by `ENV_LOCK`.
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_CACHE_RAM_MIB") }
    }

    #[test]
    fn cache_ram_default_on_16gb_box() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();
        // 16 GB → 0.20*16 = 3.2 GiB, clamped to the 16 GB-tier cap (2 GiB).
        assert_eq!(resolve_cache_ram_mib(16.0), 2048);
    }

    #[test]
    fn cache_ram_default_on_8gb_box() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();
        // 8 GB → 0.20*8 = 1.6 GiB, clamped to the <12 GB-tier cap (512 MiB) so a
        // chat model leaves room for an embedder to co-reside.
        assert_eq!(resolve_cache_ram_mib(8.0), 512);
    }

    #[test]
    fn cache_ram_12gb_box_leaves_room_for_two_models() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();
        // ~12 GB (reported 11.6 on a "12 GB" VM): capped at 1 GiB, not ~2.9 GiB.
        assert_eq!(resolve_cache_ram_mib(11.6), 1024);
        assert_eq!(resolve_cache_ram_mib(12.0), 1024);
    }

    #[test]
    fn cache_ram_caps_on_large_ram() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();
        // 128 GB → 0.20*128 = 25.6 GiB unbounded, clamped to the 4 GiB cap.
        assert_eq!(resolve_cache_ram_mib(128.0), 4096);
        // 32 GB workstation keeps the full 4 GiB benefit.
        assert_eq!(resolve_cache_ram_mib(32.0), 4096);
    }

    #[test]
    fn cache_ram_zero_on_no_ram_info() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();
        assert_eq!(resolve_cache_ram_mib(0.0), 0);
        assert_eq!(resolve_cache_ram_mib(-1.0), 0);
        assert_eq!(resolve_cache_ram_mib(f32::NAN), 0);
    }

    #[test]
    fn cpu_ctx_size_scales_with_total_ram() {
        // 8 GB class → 2048; 12/16 GB → 4096; 32 GB+ → 8192; unknown → 4096.
        assert_eq!(cpu_ctx_size(7.6), 2048);
        assert_eq!(cpu_ctx_size(11.6), 4096);
        assert_eq!(cpu_ctx_size(16.0), 4096);
        assert_eq!(cpu_ctx_size(32.0), 8192);
        assert_eq!(cpu_ctx_size(0.0), 4096);
    }

    #[test]
    fn plan_cpu_ctx_is_ram_tiered() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_overrides();
        // CPU, non-VLM: ctx tracks total RAM.
        let p12 = plan_runtime(GpuVendor::None, 11.6, 0.0, 1.3, 0.0, false);
        assert_eq!(p12.ctx_size, 4096);
        let p8 = plan_runtime(GpuVendor::None, 8.0, 0.0, 1.3, 0.0, false);
        assert_eq!(p8.ctx_size, 2048);
    }

    #[test]
    fn cpu_parallel_defaults_to_one() {
        let _g = ENV_LOCK.lock().unwrap();
        // SAFETY: process-global env mutation, gated by ENV_LOCK.
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_PARALLEL") }
        assert_eq!(resolve_cpu_parallel(), 1);
    }

    #[test]
    fn cpu_parallel_env_override_clamps() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var("LMFORGE_LLAMACPP_PARALLEL", "4") }
        assert_eq!(resolve_cpu_parallel(), 4);
        unsafe { std::env::set_var("LMFORGE_LLAMACPP_PARALLEL", "0") }
        assert_eq!(resolve_cpu_parallel(), 1, "clamped up to 1");
        unsafe { std::env::set_var("LMFORGE_LLAMACPP_PARALLEL", "999") }
        assert_eq!(resolve_cpu_parallel(), 16, "clamped down to 16");
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_PARALLEL") }
    }

    // ── role_cache_ram_args (P0: embed/rerank prompt-cache OOM fix) ─────────

    #[test]
    fn role_cache_ram_args_embed_forces_zero() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();
        assert_eq!(
            role_cache_ram_args(ModelRole::Embed, 16.0),
            vec!["--cache-ram".to_string(), "0".to_string()]
        );
    }

    #[test]
    fn role_cache_ram_args_rerank_forces_zero() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();
        assert_eq!(
            role_cache_ram_args(ModelRole::Rerank, 32.0),
            vec!["--cache-ram".to_string(), "0".to_string()]
        );
    }

    #[test]
    fn role_cache_ram_args_embed_forces_zero_even_on_huge_ram_box() {
        // Regression guard: a workstation-class box must NOT let embed/rerank
        // inherit the chat tier's biggest budget (4096 MiB) — the whole point
        // is these roles never get a nonzero cache.
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();
        assert_eq!(
            role_cache_ram_args(ModelRole::Embed, 128.0),
            vec!["--cache-ram".to_string(), "0".to_string()]
        );
    }

    #[test]
    fn role_cache_ram_args_chat_uses_nonzero_tiered_budget() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();
        // 16 GB → tier cap 2048 MiB (see resolve_cache_ram_mib doc table).
        let args = role_cache_ram_args(ModelRole::Chat, 16.0);
        assert_eq!(args, vec!["--cache-ram".to_string(), "2048".to_string()]);
    }

    #[test]
    fn role_cache_ram_args_chat_empty_when_budget_is_zero() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();
        // No RAM info → resolve_cache_ram_mib returns 0 → chat omits the flag
        // entirely (distinct from embed/rerank's explicit "0").
        assert!(role_cache_ram_args(ModelRole::Chat, 0.0).is_empty());
    }

    // ── Batch 2 §2.4: flash-attn / KV-quant perf flags ──────────────────────

    #[test]
    fn flash_attn_args_present_for_cuda_variants() {
        use crate::engine::variant::LlamaVariant;
        for v in [LlamaVariant::Cuda12, LlamaVariant::Cuda13] {
            let args = flash_attn_args(v);
            assert_eq!(
                args,
                vec!["--flash-attn".to_string(), "on".to_string()],
                "variant={v:?}"
            );
        }
    }

    #[test]
    fn flash_attn_args_absent_for_non_cuda_variants() {
        use crate::engine::variant::LlamaVariant;
        for v in [LlamaVariant::Vulkan, LlamaVariant::Cpu] {
            assert!(
                flash_attn_args(v).is_empty(),
                "variant={v:?} must not get --flash-attn"
            );
        }
    }

    // KV-quant reads `LMFORGE_KV_QUANT` via `std::env::var`, so — like every
    // other env-var test in this file — it must serialise on `ENV_LOCK`.
    // Unlike the known-flaky `cli::start::tests::confirm_allows_experimental_with_env`
    // (which sets/unsets with NO lock at all), every access here happens
    // while holding `_g`, so cargo's parallel test runner can't interleave
    // a read from another thread between our set and our assert.
    #[test]
    fn kv_quant_args_present_when_env_set_to_q8_0() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var(LMFORGE_KV_QUANT_ENV, "q8_0") };
        let args = kv_quant_args();
        unsafe { std::env::remove_var(LMFORGE_KV_QUANT_ENV) };
        assert_eq!(
            args,
            vec![
                "--cache-type-k".to_string(),
                "q8_0".to_string(),
                "--cache-type-v".to_string(),
                "q8_0".to_string(),
            ]
        );
    }

    #[test]
    fn kv_quant_args_empty_when_env_unset() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var(LMFORGE_KV_QUANT_ENV) };
        assert!(kv_quant_args().is_empty());
    }

    #[test]
    fn kv_quant_args_empty_for_unrecognised_value() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var(LMFORGE_KV_QUANT_ENV, "q4_0") };
        let args = kv_quant_args();
        unsafe { std::env::remove_var(LMFORGE_KV_QUANT_ENV) };
        assert!(
            args.is_empty(),
            "only the exact value `q8_0` is supported today"
        );
    }

    // ── pooled-role batch sizing (Embed / Rerank) ─────────────────────────

    #[test]
    fn pooling_window_defaults_to_2048_capped_by_trained_context() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var(LMFORGE_LLAMACPP_POOLING_BATCH_ENV) };
        assert_eq!(pooling_window(Some(40960)), 2048); // Qwen3-Reranker
        assert_eq!(pooling_window(Some(1024)), 1024); // jina-reranker-v2
        assert_eq!(pooling_window(None), 2048);
        assert_eq!(pooling_window(Some(0)), 2048);
    }

    #[test]
    fn pooling_window_env_override_is_clamped() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var(LMFORGE_LLAMACPP_POOLING_BATCH_ENV, "4096") };
        let raised = pooling_window(Some(8192));
        unsafe { std::env::set_var(LMFORGE_LLAMACPP_POOLING_BATCH_ENV, "16") };
        let floored = pooling_window(None);
        unsafe { std::env::set_var(LMFORGE_LLAMACPP_POOLING_BATCH_ENV, "lots") };
        let ignored = pooling_window(None);
        unsafe { std::env::remove_var(LMFORGE_LLAMACPP_POOLING_BATCH_ENV) };
        assert_eq!(raised, 4096);
        assert_eq!(floored, 256);
        assert_eq!(ignored, 2048);
    }

    fn facts(
        arch: &str,
        pooling: Option<u64>,
        ctx_train: u64,
        causal: Option<bool>,
    ) -> crate::model::gguf_inspect::RerankHeadInfo {
        crate::model::gguf_inspect::RerankHeadInfo {
            architecture: Some(arch.to_string()),
            pooling_type: pooling,
            context_length: Some(ctx_train),
            causal_attention: causal,
            vocab_size: Some(151_669),
            ..Default::default()
        }
    }

    #[test]
    fn rerank_fits_a_whole_pair_per_micro_batch_and_one_window_per_slot() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var(LMFORGE_LLAMACPP_POOLING_BATCH_ENV) };
        let qwen = facts("qwen3", Some(4), 40960, None);
        let gpu = pooled_plan(ModelRole::Rerank, false, Some(&qwen));
        assert_eq!(gpu.batch, Some(2048));
        assert_eq!(gpu.gpu_ctx, Some(8192));
        assert_eq!(gpu.gpu_parallel, Some(4));
        assert_eq!(
            gpu.batch_args(),
            ["--batch-size", "2048", "--ubatch-size", "2048"]
        );
        // jina-reranker-v2: window capped by the 1024 trained context.
        let jina = facts("bert", None, 1024, Some(false));
        assert_eq!(
            pooled_plan(ModelRole::Rerank, false, Some(&jina)).gpu_ctx,
            Some(4096)
        );
        // CPU: batch only; context/slots come from the CPU block.
        let cpu = pooled_plan(ModelRole::Rerank, true, Some(&qwen));
        assert_eq!(
            (cpu.batch, cpu.gpu_ctx, cpu.gpu_parallel),
            (Some(2048), None, None)
        );
    }

    #[test]
    fn last_pooled_embedder_keeps_default_batch_and_caps_context() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::remove_var(LMFORGE_LLAMACPP_POOLING_BATCH_ENV);
            std::env::remove_var(LMFORGE_LLAMACPP_EMBED_CTX_ENV);
        }
        // Qwen3-Embedding: pooling LAST (3), trained 32768.
        let qwen = facts("qwen3", Some(3), 32768, None);
        let p = pooled_plan(ModelRole::Embed, false, Some(&qwen));
        assert_eq!(
            p.batch, None,
            "LAST pooling splits; a big batch only adds logits buffer"
        );
        assert!(p.batch_args().is_empty());
        assert_eq!(p.gpu_ctx, Some(8192));
        assert_eq!(p.gpu_parallel, None, "unified: one input may use all 8192");
    }

    #[test]
    fn mean_pooled_encoder_embedder_gets_a_whole_input_batch() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::remove_var(LMFORGE_LLAMACPP_POOLING_BATCH_ENV);
            std::env::remove_var(LMFORGE_LLAMACPP_EMBED_CTX_ENV);
        }
        // bge-m3: bert, mean pooling (1), trained 8192. The batch stays at the
        // window: it bounds the ~batch × vocab × 4 B pinned host buffer.
        let bge = facts("bert", Some(1), 8192, Some(false));
        let p = pooled_plan(ModelRole::Embed, false, Some(&bge));
        assert_eq!(p.batch, Some(2048));
        assert_eq!(p.gpu_ctx, Some(8192));
        // A mean-pooled *decoder* pays the logits buffer: pooling window.
        let dec = facts("qwen2", Some(1), 32768, None);
        assert_eq!(
            pooled_plan(ModelRole::Embed, false, Some(&dec)).batch,
            Some(2048)
        );
        // nomic-embed (2048 trained): context never below the batch.
        let nomic = facts("nomic-bert", Some(1), 2048, Some(false));
        let p = pooled_plan(ModelRole::Embed, false, Some(&nomic));
        assert_eq!((p.batch, p.gpu_ctx), (Some(2048), Some(2048)));
        // Unknown pooling (facts unreadable) is treated as unsplittable.
        assert_eq!(pooled_plan(ModelRole::Embed, false, None).batch, Some(2048));
    }

    #[test]
    fn embed_context_override_is_clamped_and_capped() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var(LMFORGE_LLAMACPP_EMBED_CTX_ENV, "32768") };
        let raised = embed_ctx(Some(32768));
        let capped = embed_ctx(Some(16384));
        unsafe { std::env::set_var(LMFORGE_LLAMACPP_EMBED_CTX_ENV, "10") };
        let floored = embed_ctx(None);
        unsafe { std::env::remove_var(LMFORGE_LLAMACPP_EMBED_CTX_ENV) };
        assert_eq!((raised, capped, floored), (32768, 16384, 512));
    }

    #[test]
    fn offload_decision_uses_the_models_own_headroom() {
        // 2026-10-06 Ubuntu QA: bge-reranker (0.59 GB) with 1.53 GB free.
        // The flat 1.0 GB headroom planned a partial offload (ngl 89) that the
        // host-RAM gate then refused; its real non-weight footprint is ~0.4 GB.
        assert_eq!(discrete_ngl(1.534, 0.592, 1.0), 89);
        let bge_headroom = pooled_scratch_gb(Some(2048), None, true) + GPU_CONTEXT_GB;
        assert_eq!(discrete_ngl(1.534, 0.592, bge_headroom), 99);
        // Genuinely too big → proportional, never 0 or 99.
        assert_eq!(discrete_ngl(3.0, 5.0, 1.0), 39);
        assert_eq!(discrete_ngl(0.5, 5.0, 1.0), 0);
        assert_eq!(discrete_ngl(100.0, 0.0, 1.0), 0);
    }

    #[test]
    fn chat_has_no_pooled_sizing() {
        assert_eq!(
            pooled_plan(ModelRole::Chat, false, None),
            PooledPlan::default()
        );
    }

    #[test]
    fn pooled_scratch_matches_measured_logits_buffer() {
        // Measured (b9861, CUDA, Qwen3-Reranker-0.6B): 299 MiB @512, 1201 MiB @2048.
        let qwen = facts("qwen3", Some(4), 40960, None);
        let at_512 = pooled_scratch_gb(Some(512), Some(&qwen), false);
        let at_2048 = pooled_scratch_gb(Some(2048), Some(&qwen), false);
        assert!((at_512 - (299.0 / 1024.0)).abs() < 0.07, "{at_512}");
        assert!((at_2048 - (1201.0 / 1024.0)).abs() < 0.07, "{at_2048}");
        // Encoders: no LM head (bge-m3 measured 56 MiB @2048, 320 MiB @8192).
        assert!((pooled_scratch_gb(Some(2048), None, true) - 0.078).abs() < 0.03);
        assert!((pooled_scratch_gb(Some(8192), None, true) - 0.3125).abs() < 0.03);
    }

    #[test]
    fn cpu_context_holds_one_window_per_slot_for_pooled_roles() {
        // Default CPU plan (RAM-tiered 4096, 1 slot) already fits a 2048 window.
        assert_eq!(cpu_ctx_for_role(4096, Some(2048), 1), 4096);
        // Operator asked for 4 slots / 4096 ctx: raise so each slot holds 2048.
        assert_eq!(cpu_ctx_for_role(4096, Some(2048), 4), 8192);
        // Operator shrank ctx below the window.
        assert_eq!(cpu_ctx_for_role(1024, Some(2048), 1), 2048);
        // Chat is untouched.
        assert_eq!(cpu_ctx_for_role(1024, None, 4), 1024);
    }

    #[test]
    fn role_cache_ram_args_chat_respects_env_override() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var("LMFORGE_LLAMACPP_CACHE_RAM_MIB", "777") }
        assert_eq!(
            role_cache_ram_args(ModelRole::Chat, 16.0),
            vec!["--cache-ram".to_string(), "777".to_string()]
        );
        clear_cache_ram_override();
    }

    #[test]
    fn cache_ram_env_override_wins() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_cache_ram_override();

        unsafe { std::env::set_var("LMFORGE_LLAMACPP_CACHE_RAM_MIB", "8192") }
        // Override exceeds the default cap — operator opt-in to bigger cache.
        assert_eq!(resolve_cache_ram_mib(16.0), 8192);

        // 0 disables the cache entirely.
        unsafe { std::env::set_var("LMFORGE_LLAMACPP_CACHE_RAM_MIB", "0") }
        assert_eq!(resolve_cache_ram_mib(16.0), 0);

        clear_cache_ram_override();
    }

    // ── resolve_executable ───────────────────────────────────────────────────
    //
    // All four tests mutate `LMFORGE_LLAMACPP_BIN`. Reuse the module-level
    // `ENV_LOCK` mutex so cargo's parallel test runner can't interleave them:
    // one test setting the var while another reads it would otherwise produce
    // intermittent failures like
    //   `assertion left == right failed` (saw the override path on a "no env"
    //   test, or saw "llama-server" on the override test).

    #[test]
    fn resolve_executable_prefers_engines_dir() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_BIN") };

        let dir = std::env::temp_dir().join("lmforge_test_resolve_engines_dir");
        let _ = std::fs::remove_dir_all(&dir);
        let engines = dir.join("engines");
        std::fs::create_dir_all(&engines).unwrap();
        let bin = engines.join("llama-server");
        std::fs::write(&bin, "fake").unwrap();

        // No variant_dir → falls through to legacy flat layout.
        let resolved = resolve_executable("llama-server", &dir, None);
        assert_eq!(resolved, bin);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_executable_falls_back_to_path_when_missing() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_BIN") };

        let dir = std::env::temp_dir().join("lmforge_test_resolve_no_binary");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("engines")).unwrap();

        let resolved = resolve_executable("llama-server", &dir, None);
        // No file anywhere → PATH fallback.
        assert_eq!(resolved, PathBuf::from("llama-server"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_executable_env_override_wins() {
        let _g = ENV_LOCK.lock().unwrap();

        let dir = std::env::temp_dir().join("lmforge_test_resolve_env_override");
        let _ = std::fs::remove_dir_all(&dir);
        let engines = dir.join("engines");
        std::fs::create_dir_all(&engines).unwrap();
        let staged = engines.join("llama-server");
        std::fs::write(&staged, "staged").unwrap();
        let custom = dir.join("custom-llama-server");
        std::fs::write(&custom, "custom").unwrap();

        unsafe { std::env::set_var("LMFORGE_LLAMACPP_BIN", custom.to_string_lossy().to_string()) };
        let resolved = resolve_executable("llama-server", &dir, None);
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_BIN") };

        assert_eq!(resolved, custom);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_executable_env_override_ignored_when_missing_file() {
        let _g = ENV_LOCK.lock().unwrap();

        let dir = std::env::temp_dir().join("lmforge_test_resolve_env_override_bad");
        let _ = std::fs::remove_dir_all(&dir);
        let engines = dir.join("engines");
        std::fs::create_dir_all(&engines).unwrap();
        let staged = engines.join("llama-server");
        std::fs::write(&staged, "staged").unwrap();

        unsafe { std::env::set_var("LMFORGE_LLAMACPP_BIN", "/nonexistent/path") };
        let resolved = resolve_executable("llama-server", &dir, None);
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_BIN") };

        // Bad override → fall through to engines dir.
        assert_eq!(resolved, staged);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // ── variant-aware resolve_executable (C-3) ──────────────────────────────
    //
    // The new layout is `<data_dir>/engines/llamacpp/variants/<id>/llama-server`.
    // Variant tree wins over the legacy flat `<data_dir>/engines/llama-server`
    // path. Env override (LMFORGE_LLAMACPP_BIN) still wins over both.

    #[test]
    fn resolve_executable_prefers_variant_dir_over_legacy_flat() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_BIN") };

        let dir = std::env::temp_dir().join("lmforge_test_resolve_variant_wins");
        let _ = std::fs::remove_dir_all(&dir);
        let engines = dir.join("engines");
        std::fs::create_dir_all(&engines).unwrap();

        // Both layouts present — variant must win.
        let legacy = engines.join("llama-server");
        std::fs::write(&legacy, "legacy").unwrap();
        let variant = engines.join("llamacpp").join("variants").join("cuda12");
        std::fs::create_dir_all(&variant).unwrap();
        let variant_bin = variant.join("llama-server");
        std::fs::write(&variant_bin, "cuda12").unwrap();

        let resolved = resolve_executable("llama-server", &dir, Some(&variant));
        assert_eq!(
            resolved, variant_bin,
            "variant_dir/llama-server must win over legacy <engines>/llama-server"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_executable_falls_through_to_legacy_when_variant_missing() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_BIN") };

        let dir = std::env::temp_dir().join("lmforge_test_resolve_variant_empty");
        let _ = std::fs::remove_dir_all(&dir);
        let engines = dir.join("engines");
        std::fs::create_dir_all(&engines).unwrap();

        // Variant dir exists but is EMPTY — no llama-server inside.
        let variant = engines.join("llamacpp").join("variants").join("vulkan");
        std::fs::create_dir_all(&variant).unwrap();
        // Legacy flat binary IS present.
        let legacy = engines.join("llama-server");
        std::fs::write(&legacy, "legacy").unwrap();

        let resolved = resolve_executable("llama-server", &dir, Some(&variant));
        assert_eq!(
            resolved, legacy,
            "empty variant dir must fall through to legacy flat layout"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_executable_path_fallback_when_variant_dir_passed_but_nothing_installed() {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_BIN") };

        let dir = std::env::temp_dir().join("lmforge_test_resolve_variant_no_anything");
        let _ = std::fs::remove_dir_all(&dir);
        let engines = dir.join("engines");
        std::fs::create_dir_all(&engines).unwrap();
        let variant = engines.join("llamacpp").join("variants").join("cpu");
        std::fs::create_dir_all(&variant).unwrap();

        let resolved = resolve_executable("llama-server", &dir, Some(&variant));
        // Nothing installed anywhere → bare basename, picked up via PATH.
        assert_eq!(resolved, PathBuf::from("llama-server"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_executable_env_override_wins_over_variant_dir() {
        let _g = ENV_LOCK.lock().unwrap();

        let dir = std::env::temp_dir().join("lmforge_test_resolve_env_beats_variant");
        let _ = std::fs::remove_dir_all(&dir);
        let engines = dir.join("engines");
        std::fs::create_dir_all(&engines).unwrap();

        let variant = engines.join("llamacpp").join("variants").join("cuda13");
        std::fs::create_dir_all(&variant).unwrap();
        let variant_bin = variant.join("llama-server");
        std::fs::write(&variant_bin, "cuda13").unwrap();

        let custom = dir.join("hand-rolled-llama-server");
        std::fs::write(&custom, "custom").unwrap();

        unsafe { std::env::set_var("LMFORGE_LLAMACPP_BIN", custom.to_string_lossy().to_string()) };
        let resolved = resolve_executable("llama-server", &dir, Some(&variant));
        unsafe { std::env::remove_var("LMFORGE_LLAMACPP_BIN") };

        assert_eq!(
            resolved, custom,
            "LMFORGE_LLAMACPP_BIN must win over variant tree (developer escape hatch)"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plan_env_overrides_behave_correctly() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_overrides();

        unsafe {
            std::env::set_var("LMFORGE_LLAMACPP_NGL", "32");
            std::env::set_var("LMFORGE_LLAMACPP_CTX", "16384");
        }
        let p = plan_runtime(GpuVendor::Nvidia, 32.0, 16.0, 5.0, 0.0, true);
        assert_eq!(p.ngl, 32);
        assert_eq!(p.ctx_size, 16384);

        unsafe {
            std::env::set_var("LMFORGE_LLAMACPP_NGL", "9999");
            std::env::remove_var("LMFORGE_LLAMACPP_CTX");
        }
        let p = plan_runtime(GpuVendor::Nvidia, 32.0, 16.0, 5.0, 0.0, false);
        assert_eq!(p.ngl, 99, "ngl override must clamp to 99");

        unsafe {
            std::env::remove_var("LMFORGE_LLAMACPP_NGL");
            std::env::set_var("LMFORGE_LLAMACPP_CTX", "128");
        }
        let p = plan_runtime(GpuVendor::Nvidia, 32.0, 16.0, 4.0, 0.5, true);
        assert_eq!(
            p.ctx_size, 8192,
            "ctx override below 512 floor must be ignored"
        );

        clear_overrides();
    }
}
