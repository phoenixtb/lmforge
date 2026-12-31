use anyhow::{Result, bail};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::engine::adapter::{ActiveEngine, EngineAdapter, EngineAdapterInstance, ModelRole};
use crate::engine::keepalive::{self, KeepAlive};
use crate::engine::manager::{
    EngineState, EngineStatus, LoadErrorSeverity, ModelHandle, ModelLoadError, ModelSlot,
};
use crate::engine::registry::EngineConfig;
use crate::engine::residency::{Residency, ResidencyKind};
use crate::hardware::vram::MemoryLimits;

// ── ActiveSlot ───────────────────────────────────────────────────────────────

/// An active, in-process engine slot managed by `ProcessPoolResidency`.
pub struct ActiveSlot {
    pub engine: ActiveEngine,
    pub port: u16,
    pub last_accessed: u64,
    pub keep_alive: KeepAlive,
    /// Byte-size of the model weights — used for VRAM budgeting and the
    /// calibration cache. Sourced from the model index at load time.
    pub size_bytes: u64,
    /// Footprint (GB), split by where it lives: the plan, or what the load
    /// took from the GPU when that was more. Counted against the configured
    /// memory limits.
    pub gpu_gb: f32,
    pub ram_gb: f32,
    pub status: EngineStatus,
    pub role: ModelRole,
    /// Reference-counted inflight counter. Incremented by the manager before
    /// handing a `ModelHandle` back to the request path; decremented when the
    /// `InflightGuard` that wraps the handle drops. The value is shared between
    /// the slot and all `ModelHandle`s issued for it, so the eviction path
    /// always sees the live count without a separate message round-trip.
    pub inflight: Arc<AtomicU32>,
}

// ── LRU helper ───────────────────────────────────────────────────────────────

/// Pick the least-recently-used model id among *idle* slots (`inflight == 0`).
///
/// Slots that are actively serving a request (`inflight > 0`) are filtered out
/// entirely — they are never eviction victims, because stopping the engine would
/// abort the in-flight request. Returns `None` when every candidate is busy (the
/// caller then enforces admission control: reject rather than over-commit). Pure
/// so the policy is unit-testable without spawning engines. Items are
/// `(id, last_accessed, inflight)`.
pub(crate) fn lru_idle_model_id<'a>(
    slots: impl IntoIterator<Item = (&'a String, u64, u32)>,
) -> Option<String> {
    slots
        .into_iter()
        .filter(|(_, _, inflight)| *inflight == 0)
        .min_by_key(|(_, last_accessed, _)| *last_accessed)
        .map(|(id, _, _)| id.clone())
}

// ── ProcessPoolResidency ──────────────────────────────────────────────────────

/// Per-model-process residency strategy.
///
/// This is the battle-tested pool logic extracted verbatim from `EngineManager`.
/// One OS process (and one TCP port) per loaded model; LMForge owns admission
/// control, LRU eviction, health polling, crash reaping, and TTL sweeps.
///
/// Used by every engine except oMLX (which uses `SharedServerResidency` after
/// Phase 3). During Phase 1–2 oMLX is still routed through this strategy while
/// `SharedServerResidency` is built and validated behind the
/// `LMFORGE_OMLX_SHARED` flag.
pub struct ProcessPoolResidency {
    pub(crate) config: EngineConfig,
    pub(crate) adapter: EngineAdapterInstance,
    pub(crate) base_engine_port: u16,
    pub(crate) data_dir: PathBuf,
    pub(crate) models_dir: PathBuf,
    pub(crate) logs_dir: PathBuf,
    pub(crate) state: Arc<RwLock<EngineState>>,
    pub(crate) active_slots: std::collections::HashMap<String, ActiveSlot>,
    pub(crate) global_keep_alive: KeepAlive,
    pub(crate) max_loaded_models: u32,
    pub(crate) limits: MemoryLimits,
    pub(crate) calibration: crate::engine::calibration::CalibrationStore,
    pub(crate) status_tx: tokio::sync::broadcast::Sender<EngineState>,
}

impl ProcessPoolResidency {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: EngineConfig,
        adapter: EngineAdapterInstance,
        base_engine_port: u16,
        data_dir: PathBuf,
        models_dir: PathBuf,
        global_keep_alive: KeepAlive,
        max_loaded_models: u32,
        limits: MemoryLimits,
        status_tx: tokio::sync::broadcast::Sender<EngineState>,
    ) -> Self {
        let logs_dir = data_dir.join("logs");
        let calibration = crate::engine::calibration::CalibrationStore::load(&data_dir);
        let state = Arc::new(RwLock::new(EngineState {
            overall_status: EngineStatus::Ready,
            engine_id: config.id.clone(),
            engine_version: config.version.clone(),
            running_models: std::collections::HashMap::new(),
            metrics: crate::engine::manager::EngineMetrics::default(),
            last_errors: std::collections::HashMap::new(),
            dismissed_errors: std::collections::HashMap::new(),
        }));

        Self {
            config,
            adapter,
            base_engine_port,
            data_dir,
            models_dir,
            logs_dir,
            state,
            active_slots: std::collections::HashMap::new(),
            global_keep_alive,
            max_loaded_models,
            limits,
            calibration,
            status_tx,
        }
    }

    // ── Internal helpers ──────────────────────────────────────────────────────

    /// Broadcast current state snapshot to all subscribers (tray, SSE, Tauri events).
    /// Call this after every mutation to `self.state`.
    async fn notify(&self) {
        {
            let mut state = self.state.write().await;
            for (model_id, active) in &self.active_slots {
                let Some(slot) = state.running_models.get_mut(model_id) else {
                    continue;
                };
                slot.spec_mode = active.engine.spec_mode;
                slot.spec_stats = active
                    .engine
                    .spec_observer
                    .as_ref()
                    .filter(|o| o.has_samples())
                    .map(|o| o.snapshot());
            }
        }
        let snapshot = self.state.read().await.clone();
        let _ = self.status_tx.send(snapshot);
    }

    /// Read this model's stderr log, build a `ModelLoadError`, and insert it
    /// into `EngineState.last_errors`. Caps the map at `MAX_LAST_ERRORS` by
    /// evicting the oldest entries (FIFO on `at`).
    async fn record_load_failure(
        &self,
        model_id: &str,
        err: &anyhow::Error,
        severity: LoadErrorSeverity,
    ) {
        let stderr_tail = crate::logging::rotation::read_stderr_tail(&self.logs_dir, model_id);
        let entry = ModelLoadError {
            at: chrono::Utc::now().to_rfc3339(),
            stderr_tail,
            message: format!("{err}"),
            severity,
            count: 1,
        };
        self.state.write().await.record_error(model_id, entry);
    }

    /// Record a cold-load failure, remove the in-progress slot, emit metrics, and
    /// broadcast state. All four cold-load error paths call this before returning Err.
    async fn fail_load(
        &mut self,
        model_id: &str,
        err: &anyhow::Error,
        severity: LoadErrorSeverity,
        load_started: std::time::Instant,
    ) {
        self.record_load_failure(model_id, err, severity).await;
        self.state.write().await.running_models.remove(model_id);
        crate::server::metrics::observe_model_load(
            model_id,
            false,
            load_started.elapsed().as_secs_f64(),
        );
        self.notify().await;
    }

    /// Sync the `lmforge_active_models` gauge to the current slot count.
    ///
    /// Must be called after *every* mutation of `active_slots` (insert or
    /// remove) — see QUALITY-PLAN-2026-09 §1.3. Before this helper existed,
    /// the load path and the two manual-unload paths (`unload_model`,
    /// `unload_all`) updated the gauge but the TTL sweep and crash-reap
    /// paths in `heartbeat_tick` did not, so the gauge silently drifted from
    /// reality after an idle model was auto-evicted or an engine crashed.
    /// Observed live: gauge=2 with `running_models: []` and no llama-server
    /// process left running.
    fn sync_active_models_gauge(&self) {
        crate::server::metrics::set_active_models(self.active_slots.len() as u64);
    }

    async fn stop_slot(&self, active: &mut ActiveSlot) -> Result<()> {
        let _ = self.adapter.stop(&mut active.engine).await;
        let pid_file = self
            .data_dir
            .join("engines")
            .join(format!("{}_{}.pid", self.config.id, active.port));
        let _ = std::fs::remove_file(pid_file);
        Ok(())
    }

    /// Sum of estimated VRAM footprint (GB) for every currently-resident
    /// slot, per the same size-only heuristic
    /// ([`crate::hardware::vram::estimate_model_vram`]) the CPU-only
    /// residency path uses. Shared by the CPU-only admission branch and the
    /// GPU probe-failure ledger fallback in [`Self::memory_free_gb`].
    fn resident_footprint_sum_gb(&self) -> f32 {
        self.active_slots
            .values()
            .map(|s| crate::hardware::vram::estimate_model_vram(s.size_bytes))
            .sum()
    }

    /// Memory (GB) currently free to admit *another* model. Accelerator-aware:
    /// - **Discrete GPU / unified memory**: live free VRAM from
    ///   [`crate::hardware::vram::get_free_vram`], which already nets out our own
    ///   resident models and other GPU consumers. On probe failure (`None` —
    ///   e.g. `nvidia-smi` missing/erroring, distinct from a successful "0 GB
    ///   free" reading) we do NOT silently degrade to CPU planning; instead
    ///   fall back to a ledger estimate (`profile.vram_gb` minus our own
    ///   resident footprints) so a healthy GPU box with a flaky probe still
    ///   gets GPU-shaped admission decisions.
    /// - **CPU-only** (`GpuVendor::None`): safety-first admission control
    ///   ([`crate::hardware::vram::cpu_residency_free`]) — the tighter of live
    ///   `available` RAM minus an OS reserve and a hard total-RAM footprint cap.
    ///
    /// The configured limits then lower the result.
    fn memory_free_gb(&self, profile: &crate::hardware::probe::HardwareProfile) -> f32 {
        self.within_limits(profile, self.probed_free_gb(profile))
    }

    /// Lower `free_gb` to what the limits for this kind of memory leave.
    fn within_limits(
        &self,
        profile: &crate::hardware::probe::HardwareProfile,
        free_gb: f32,
    ) -> f32 {
        use crate::hardware::{probe::GpuVendor, vram::free_within_limit};
        let gpu_used: f32 = self.active_slots.values().map(|s| s.gpu_gb).sum();
        let ram_used: f32 = self.active_slots.values().map(|s| s.ram_gb).sum();
        if matches!(profile.gpu_vendor, GpuVendor::None) {
            return free_within_limit(free_gb, self.limits.system_gb, ram_used);
        }
        let free_gb = free_within_limit(free_gb, self.limits.gpu_gb, gpu_used);
        if profile.unified_mem {
            free_within_limit(free_gb, self.limits.system_gb, gpu_used + ram_used)
        } else {
            free_gb
        }
    }

    /// How much GPU memory llama-server must leave free so that a context it
    /// sizes itself stays within the limits. `None` when they allow all of
    /// `probed_gb`, or when the context is fixed and so in the plan.
    fn fit_target_mib(
        probed_gb: f32,
        allowed_gb: f32,
        vendor: crate::hardware::probe::GpuVendor,
        plan: &crate::engine::adapter::LoadPlan,
    ) -> Option<u32> {
        // llama-server's own default for `--fit-target`.
        const DEFAULT_MIB: f32 = 1024.0;
        if !plan.runtime.ctx_fitted || probed_gb <= allowed_gb {
            return None;
        }
        let free_gb = probed_gb + crate::hardware::vram::vram_pad_gb(vendor);
        let reserve_gb = free_gb - allowed_gb + plan.footprint.spec_gb.max(0.0);
        Some((reserve_gb * 1024.0).max(DEFAULT_MIB).ceil() as u32)
    }

    /// Make the plan of a model whose context the engine sizes fit a limit on
    /// GPU memory.
    /// Sizes measured without a limit do not apply, and no draft model: it gets
    /// as much context as the model, on top of what `--fit-target` leaves.
    /// Returns whether the plan is such a one.
    fn plan_within_limits(
        &self,
        unified_mem: bool,
        plan: &mut crate::engine::adapter::LoadPlan,
    ) -> bool {
        use crate::engine::speculative::{SpecMode, SpecResolved};
        let gpu_limited =
            self.limits.gpu_gb.is_some() || (unified_mem && self.limits.system_gb.is_some());
        if !plan.runtime.ctx_fitted || !gpu_limited {
            return false;
        }
        if plan.spec.mode == SpecMode::DraftModel {
            plan.spec =
                SpecResolved::off("a memory limit is set, which a draft model would exceed");
            plan.footprint.spec_gb = 0.0;
        }
        true
    }

    /// The limits as the reader of a refusal needs them; empty without any.
    fn limits_note(&self) -> String {
        [
            ("max_gpu_memory_gb", self.limits.gpu_gb),
            ("max_system_memory_gb", self.limits.system_gb),
        ]
        .iter()
        .filter_map(|(name, limit)| limit.map(|gb| format!(" ({name} = {gb} is set)")))
        .collect()
    }

    fn probed_free_gb(&self, profile: &crate::hardware::probe::HardwareProfile) -> f32 {
        use crate::hardware::probe::GpuVendor;
        use crate::hardware::vram;
        if matches!(profile.gpu_vendor, GpuVendor::None) {
            vram::cpu_residency_free(
                vram::free_system_ram_gb(),
                self.resident_footprint_sum_gb(),
                profile.total_ram_gb,
            )
        } else {
            match vram::get_free_vram(profile) {
                Some(free) => free,
                None => {
                    warn!(
                        gpu_vendor = ?profile.gpu_vendor,
                        "free-VRAM probe failed — falling back to ledger estimate \
                         (profile.vram_gb minus resident slot footprints)"
                    );
                    vram::vram_ledger_fallback(profile.vram_gb, self.resident_footprint_sum_gb())
                }
            }
        }
    }

    /// Evict least-recently-used **idle** models until the new load's memory need
    /// fits, or until only actively-serving models remain.
    async fn evict_for_memory(&mut self, needed_gb: f32) -> Result<()> {
        let profile = crate::hardware::state::identity(&self.data_dir);

        loop {
            let free_gb = self.memory_free_gb(&profile);
            if free_gb >= needed_gb || self.active_slots.is_empty() {
                break;
            }

            let Some(victim) = lru_idle_model_id(
                self.active_slots
                    .iter()
                    .map(|(k, s)| (k, s.last_accessed, s.inflight.load(Ordering::Relaxed))),
            ) else {
                break;
            };

            info!(
                "Memory budget low (free: {:.2}GB, need: {:.2}GB). Evicting idle LRU model: {}",
                free_gb, needed_gb, victim
            );
            if let Some(mut slot) = self.active_slots.remove(&victim) {
                let victim_gb = crate::hardware::vram::estimate_model_vram(slot.size_bytes);
                let _ = self.stop_slot(&mut slot).await;
                self.state.write().await.running_models.remove(&victim);
                self.wait_for_memory_release(&profile, free_gb, victim_gb, needed_gb)
                    .await;
            }
        }
        Ok(())
    }

    /// Block briefly until an eviction is actually reflected in the free-memory
    /// probe. The OS releases a killed engine's memory asynchronously (WDDM in
    /// particular lags process exit), so re-reading free memory immediately
    /// after `stop_slot` sees a stale figure — the eviction loop then either
    /// over-evicts or the admission gate below rejects a load that would fit.
    /// Exits as soon as free memory covers the need or shows a meaningful chunk
    /// of the victim's footprint back; gives up after ~3s and lets the caller
    /// proceed with whatever the probe reports.
    async fn wait_for_memory_release(
        &self,
        profile: &crate::hardware::probe::HardwareProfile,
        free_before_gb: f32,
        victim_gb: f32,
        needed_gb: f32,
    ) {
        let target = free_before_gb + (victim_gb * 0.5).max(0.1);
        for _ in 0..10 {
            let free = self.memory_free_gb(profile);
            if free >= needed_gb || free >= target {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        warn!(
            free_before_gb,
            victim_gb, "Evicted model's memory not yet visible as free after 3s — proceeding"
        );
    }

    async fn spawn_adapter_process(
        &self,
        model_id: &str,
        model_dir: &Path,
        port: u16,
        role: ModelRole,
        plan: &crate::engine::adapter::LoadPlan,
    ) -> Result<ActiveEngine> {
        let engine_pid_file = self
            .data_dir
            .join("engines")
            .join(format!("{}_{}.pid", self.config.id, port));
        if tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .is_err()
        {
            warn!(
                port,
                "Port is held — attempting orphan engine cleanup via PID file then lsof"
            );
            self.kill_leftover_engine(&engine_pid_file, port);
            let mut freed = false;
            for _ in 0..10 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if tokio::net::TcpListener::bind(("127.0.0.1", port))
                    .await
                    .is_ok()
                {
                    freed = true;
                    break;
                }
            }
            if !freed {
                bail!(
                    "Port {} is still held after cleanup. Cannot spawn engine on this port.",
                    port
                );
            }
            info!(port, "Port freed — proceeding to spawn engine");
        }

        let active = self
            .adapter
            .start(
                model_id,
                model_dir,
                port,
                &self.data_dir,
                &self.logs_dir,
                role,
                plan,
            )
            .await?;

        if let Some(pid) = active.process.id() {
            let _ = std::fs::write(&engine_pid_file, pid.to_string());
        }
        Ok(active)
    }

    /// Wait for health check of a dynamically assigned port.
    ///
    /// Polls the engine's `/health` endpoint at 1s intervals AND polls the
    /// child process for early exit. An early exit is classified from the
    /// engine's stderr log by [`early_exit_error`].
    async fn wait_slot_health(
        &self,
        model_id: &str,
        port: u16,
        engine: &mut crate::engine::adapter::ActiveEngine,
    ) -> Result<()> {
        let health_url = format!("http://127.0.0.1:{}{}", port, self.config.health_endpoint);
        let client = crate::util::net::local_client()
            .timeout(std::time::Duration::from_secs(3))
            .build()?;
        let start = std::time::Instant::now();
        let budget_secs: u64 = std::env::var("LMFORGE_HEALTH_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| (5..=900).contains(n))
            .unwrap_or(180);
        let budget = std::time::Duration::from_secs(budget_secs);
        loop {
            if let Ok(Some(status)) = engine.process.try_wait() {
                // The stderr pipe closes with the process; wait for the tee
                // task to flush the last lines before reading the log.
                if let Some(drain) = engine.stderr_drained.take() {
                    let _ = tokio::time::timeout(STDERR_DRAIN_TIMEOUT, drain).await;
                }
                let tail = crate::logging::rotation::read_stderr_tail(&self.logs_dir, model_id);
                return Err(early_exit_error(
                    model_id,
                    status.code(),
                    port,
                    tail.as_deref(),
                    crate::engine::shared_libs::host_os_release().as_deref(),
                ));
            }
            if start.elapsed() > budget {
                bail!(
                    "Engine Adapter failed health verify on port {} after {}s",
                    port,
                    budget_secs
                );
            }
            if let Ok(resp) = client.get(&health_url).send().await
                && resp.status().is_success()
            {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    /// Kill an engine this instance left behind on `port`: the one recorded in
    /// `pid_file`, then any listener whose argv mentions our data or models dir.
    /// Another instance's engine or an unrelated app is left alone —
    /// `allocate_port` then moves on to the next port.
    fn kill_leftover_engine(&self, pid_file: &Path, port: u16) {
        use crate::util::port_owner::{ENGINE_EXES, kill_owned_listeners, kill_pid, owned_roots};
        let roots = owned_roots(&[&self.data_dir, &self.models_dir]);
        if let Some(pid) = crate::util::pid_file::owned_process(pid_file, &roots, ENGINE_EXES) {
            kill_pid(pid);
        }
        let _ = std::fs::remove_file(pid_file);
        kill_owned_listeners(port, &roots, &[]);
    }

    /// Get next available port — checks both active_slots AND whether the OS port is actually free.
    fn allocate_port(&self) -> u16 {
        let used_ports: std::collections::HashSet<u16> =
            self.active_slots.values().map(|s| s.port).collect();
        let mut port = self.base_engine_port;
        loop {
            if used_ports.contains(&port) {
                port += 1;
                continue;
            }
            if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                break;
            }
            warn!(
                port,
                "Port held by un-tracked process — attempting orphan cleanup"
            );
            let pid_file = self
                .data_dir
                .join("engines")
                .join(format!("{}_{}.pid", self.config.id, port));
            self.kill_leftover_engine(&pid_file, port);
            if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                info!(port, "Port freed after orphan cleanup");
                break;
            }
            warn!(
                port,
                "Port still occupied after cleanup — skipping to next port"
            );
            port += 1;
        }
        port
    }

    /// S-2.8 fallback: retry the spawn with speculative decoding disabled.
    ///
    /// Called when the first spawn dies in <5s while spec-dec was active. Mutates
    /// `plan` to disable spec, records any broken draft pair, spawns once more, and
    /// waits for health.  Returns the new `ActiveEngine` on success.
    #[allow(clippy::too_many_arguments)]
    async fn try_speculative_retry(
        &mut self,
        model_id: &str,
        model_dir: &Path,
        port: u16,
        role: ModelRole,
        plan: &mut crate::engine::adapter::LoadPlan,
        first_error: &anyhow::Error,
        first_spec_mode: crate::engine::speculative::SpecMode,
        elapsed: std::time::Duration,
        load_started: std::time::Instant,
    ) -> Result<crate::engine::adapter::ActiveEngine> {
        warn!(
            model_id,
            port,
            elapsed_ms = elapsed.as_millis() as u64,
            first_error = %first_error,
            "Spec-dec engine died <5s after spawn — retrying once with spec=off (S-2.8)"
        );

        if first_spec_mode == crate::engine::speculative::SpecMode::DraftModel {
            let hf_repo = crate::model::index::ModelIndex::load(&self.data_dir, &self.models_dir)
                .ok()
                .and_then(|idx| idx.get(model_id).and_then(|e| e.hf_repo.clone()));
            if let Some(draft_id) =
                crate::engine::draft_pairs::lookup_draft_pair(model_id, hf_repo.as_deref())
                && let Err(rec_err) = crate::engine::draft_pairs::record_broken_pair(
                    &self.data_dir,
                    model_id,
                    &draft_id,
                    &first_error.to_string(),
                )
            {
                warn!(model_id, error = %rec_err, "Failed to record broken draft pair");
            }
        }

        plan.spec = crate::engine::speculative::SpecResolved::off(
            "S-2.8 retry: spec-dec disabled after early crash",
        );
        plan.footprint.spec_gb = 0.0;

        match self
            .spawn_adapter_process(model_id, model_dir, port, role, plan)
            .await
        {
            Ok(mut retry_engine) => {
                if let Err(e2) = self
                    .wait_slot_health(model_id, port, &mut retry_engine)
                    .await
                {
                    let _ = self.adapter.stop(&mut retry_engine).await;
                    let combined = anyhow::anyhow!(
                        "spec-dec retry with spec=off also failed: {e2} \
                         (first attempt failed in {}ms with: {first_error})",
                        elapsed.as_millis()
                    );
                    let sev = LoadErrorSeverity::for_health_failure(&e2);
                    self.fail_load(model_id, &combined, sev, load_started).await;
                    return Err(combined);
                }
                info!(
                    model_id,
                    "Spec-dec retry succeeded — slot is Ready with spec=off"
                );
                Ok(retry_engine)
            }
            Err(e2) => {
                let sev = LoadErrorSeverity::for_spawn_failure(&e2);
                let combined = anyhow::anyhow!(
                    "spec-dec retry spawn failed: {e2} \
                     (first attempt failed in {}ms with: {first_error})",
                    elapsed.as_millis()
                );
                self.fail_load(model_id, &combined, sev, load_started).await;
                Err(combined)
            }
        }
    }

    /// Core model-load path: warm-hit fast path, then VRAM-aware cold load with
    /// speculative-decoding retry (S-2.8) and calibration feedback.
    async fn ensure_model_inner(
        &mut self,
        model_id: &str,
        keep_alive_override: Option<KeepAlive>,
        for_request: bool,
    ) -> Result<ModelHandle> {
        let now = keepalive::now_secs();

        let keep_alive = keep_alive_override.unwrap_or(self.global_keep_alive);

        info!(model_id, "Model requested — checking active slots");

        let index = match crate::model::index::ModelIndex::load(&self.data_dir, &self.models_dir) {
            Ok(idx) => idx,
            Err(e) => {
                warn!(error = %e, "Failed to load models.json — index will be empty");
                crate::model::index::ModelIndex::default()
            }
        };
        let role = index
            .get(model_id)
            .map(|m| {
                if m.capabilities.reranking {
                    ModelRole::Rerank
                } else if m.capabilities.embeddings {
                    ModelRole::Embed
                } else {
                    ModelRole::Chat
                }
            })
            .unwrap_or(ModelRole::Chat);

        if let Some(slot) = self.active_slots.get_mut(model_id) {
            if slot.role != role {
                bail!(
                    "Model '{}' is already loaded as {:?} on port {}. \
                     Unload it first: POST /lf/model/unload with {{\"model\":\"{}\"}}",
                    model_id,
                    slot.role,
                    slot.port,
                    model_id
                );
            }
            slot.last_accessed = now;
            slot.keep_alive = keep_alive;
            if for_request {
                slot.inflight.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(ModelHandle {
                port: slot.port,
                inflight: slot.inflight.clone(),
            });
        }

        info!(model_id, "Cold load request for model");
        let load_started = std::time::Instant::now();

        let size_bytes = index.get(model_id).map(|m| m.size_bytes).unwrap_or(0);

        let entry_path = match index.get(model_id).map(|m| m.path.clone()) {
            Some(p) => p,
            None => {
                let fallback = self.models_dir.join(model_id).to_string_lossy().to_string();
                warn!(
                    model_id,
                    fallback_path = %fallback,
                    "Model not found in index — using fallback path. \
                     This will fail if the model ID contains characters invalid for filesystem paths (e.g. colons). \
                     Pull the model first with: lmforge pull {}",
                    model_id
                );
                fallback
            }
        };
        let model_dir = PathBuf::from(entry_path);

        let profile = crate::hardware::state::identity(&self.data_dir);
        crate::hardware::vram::wait_for_driver_after_boot(&profile).await;
        let free_before = self.memory_free_gb(&profile);
        let mut plan = self.adapter.plan_load(
            model_id,
            &model_dir,
            &self.data_dir,
            role,
            size_bytes,
            free_before,
        );

        let limited = self.plan_within_limits(profile.unified_mem, &mut plan);
        let cal_ctx = plan.runtime.ctx_size;
        let cal_key = crate::engine::calibration::signature(
            model_id,
            cal_ctx,
            plan.spec.mode,
            role,
            plan.footprint.weights_gb,
        );
        let measured_before = self.calibration.get(&cal_key).filter(|_| !limited);
        plan.footprint.calibrated_total_gb = measured_before;

        self.evict_for_memory(plan.footprint.effective_total_gb())
            .await?;

        if self.max_loaded_models > 0 && self.active_slots.len() >= self.max_loaded_models as usize
        {
            match lru_idle_model_id(
                self.active_slots
                    .iter()
                    .map(|(k, s)| (k, s.last_accessed, s.inflight.load(Ordering::Relaxed))),
            ) {
                Some(victim) => {
                    if let Some(mut slot) = self.active_slots.remove(&victim) {
                        let _ = self.stop_slot(&mut slot).await;
                        self.state.write().await.running_models.remove(&victim);
                    }
                }
                None => bail!(
                    "Cannot load '{}': model slot limit ({}) reached and all loaded \
                     models are serving requests. Retry once one becomes idle.",
                    model_id,
                    self.max_loaded_models
                ),
            }
        }

        let probed_now = self.probed_free_gb(&profile);
        let free_now = self.within_limits(&profile, probed_now);
        let mut plan = self.adapter.plan_load(
            model_id,
            &model_dir,
            &self.data_dir,
            role,
            size_bytes,
            free_now,
        );
        self.plan_within_limits(profile.unified_mem, &mut plan);
        plan.footprint.calibrated_total_gb = measured_before;
        let needed = plan.footprint.effective_total_gb();
        let base = plan.footprint.base_gb();

        if free_now < base {
            let busy = self
                .active_slots
                .values()
                .filter(|s| s.inflight.load(Ordering::Relaxed) > 0)
                .count();
            if busy > 0 {
                bail!(
                    "Insufficient memory to load '{}': needs ~{:.1} GB but only \
                     {:.1} GB free; {} loaded model(s) are serving requests and \
                     won't be evicted. Retry once they're idle.{}",
                    model_id,
                    base,
                    free_now,
                    busy,
                    self.limits_note()
                );
            } else {
                bail!(
                    "Insufficient memory to load '{}': needs ~{:.1} GB but only \
                     {:.1} GB available on this host.{}",
                    model_id,
                    base,
                    free_now,
                    self.limits_note()
                );
            }
        } else if free_now < needed
            && !matches!(plan.spec.mode, crate::engine::speculative::SpecMode::Off)
        {
            warn!(
                model_id,
                free_gb = free_now,
                needed_gb = needed,
                base_gb = base,
                spec_mode = ?plan.spec.mode,
                "Insufficient VRAM headroom for speculative decoding — loading with spec-dec disabled"
            );
            plan.spec = crate::engine::speculative::SpecResolved::off(
                "degraded: insufficient VRAM headroom for spec-dec",
            );
            plan.footprint.spec_gb = 0.0;
            plan.footprint.calibrated_total_gb = None;
        }

        // Discrete-GPU hard gate on the FULL footprint (weights + KV + scratch,
        // spec already degraded above), not just `base`. Proceeding when the KV
        // and compute buffers don't fit doesn't fail cleanly on Windows — WDDM
        // silently pages the overflow into shared system RAM, which costs 4-6x
        // decode throughput and has corrupted engine output on Blackwell
        // (2026-07-06 incident). Reject loudly instead; the eviction pass above
        // already freed everything idle. Apple unified memory is exempt (Metal
        // paging is safe and the historical behaviour is correct there), as is
        // CPU-only (its admission maths live in `cpu_residency_free`).
        let needed_final = plan.footprint.effective_total_gb();
        let discrete_gpu = !matches!(profile.gpu_vendor, crate::hardware::probe::GpuVendor::None)
            && !profile.unified_mem;
        if discrete_gpu && free_now < needed_final {
            bail!(
                "Insufficient VRAM to load '{}': needs ~{:.1} GB (weights + KV cache \
                 + compute buffers) but only {:.1} GB free after evicting idle models. \
                 Loading anyway would spill into system memory (slow, and unstable on \
                 some drivers). Unload a model or wait for busy ones to go idle.{}",
                model_id,
                needed_final,
                free_now,
                self.limits_note()
            );
        }

        // Effective planned GPU offload for THIS adapter. llama.cpp's plan
        // carries the real planned `-ngl`; every other adapter doesn't do
        // partial-offload planning — its `LoadPlan::runtime` is
        // `RuntimePlan::default()` (ngl=0) — and always runs fully on the
        // accelerator, so `99` ("fully offloaded") is the accurate value for
        // them, NOT the misleading default `0`. Resolved once here because it
        // feeds both the host-RAM admission gate below and the `/lf/status`
        // surfacing (`ModelSlot::ngl`): using the raw default for the gate
        // would treat a fully-GPU vLLM/SGLang load as 100% RAM-resident and
        // spuriously reject it on memory-tight boxes.
        let ngl = if self.config.id == "llamacpp" {
            plan.runtime.ngl
        } else {
            99
        };

        // Host-RAM admission gate for partial GPU offload (`ngl` < 99) on a
        // discrete-GPU box. In practice the VRAM gate above already rejects
        // most of these (a partial-offload plan means `needed > free` for the
        // same reason `plan_runtime` chose a partial `ngl`), but multi-GPU /
        // tensor-split configurations and future planner changes could admit
        // a plan where the VRAM check passes while a chunk of the footprint
        // is still destined for host RAM (`ngl < 99`). Previously this gate
        // (`cpu_residency_free`) only ran for `GpuVendor::None` boxes — a GPU
        // box with `ngl < 99` had no RAM check at all and could OOM the host
        // exactly like the CPU-only path is guarded against.
        if discrete_gpu {
            let ram_share_gb = crate::hardware::vram::host_ram_share_gb(needed_final, ngl);
            if ram_share_gb > 0.0 {
                warn!(
                    model_id,
                    ngl,
                    free_vram_gb = free_now,
                    model_size_gb = plan.footprint.weights_gb,
                    ram_share_gb,
                    "planned ngl < 99 on a GPU-identity box — part of the model's \
                     footprint will be resident in host RAM"
                );
                let ram_free = crate::hardware::vram::cpu_residency_free(
                    crate::hardware::vram::free_system_ram_gb(),
                    self.resident_footprint_sum_gb(),
                    profile.total_ram_gb,
                );
                let ram_free = crate::hardware::vram::free_within_limit(
                    ram_free,
                    self.limits.system_gb,
                    self.active_slots.values().map(|s| s.ram_gb).sum(),
                );
                if ram_free < ram_share_gb {
                    bail!(
                        "Insufficient host RAM to load '{}': partial GPU offload (ngl={}) \
                         leaves ~{:.1} GB of the model in host RAM but only {:.1} GB is \
                         available there (after the OS reserve / co-resident model cap). \
                         Would not fit in host RAM. Unload a model or free up RAM.{}",
                        model_id,
                        ngl,
                        ram_share_gb,
                        ram_free,
                        self.limits_note()
                    );
                }
            }
        }

        plan.runtime.fit_target_mib =
            Self::fit_target_mib(probed_now, free_now, profile.gpu_vendor, &plan);

        let vram_est_gb = plan.footprint.effective_total_gb();
        let port = self.allocate_port();

        {
            let mut state = self.state.write().await;
            state.running_models.insert(
                model_id.to_string(),
                ModelSlot {
                    model_id: model_id.to_string(),
                    port,
                    status: EngineStatus::Starting,
                    idle_secs: 0,
                    vram_est_gb,
                    ngl,
                    spec_mode: plan.spec.mode,
                    spec_stats: None,
                },
            );
        }

        let on_gpu = profile.gpu_vendor != crate::hardware::probe::GpuVendor::None;

        let mut engine = match self
            .spawn_adapter_process(model_id, &model_dir, port, role, &plan)
            .await
        {
            Ok(e) => e,
            Err(e) => {
                let sev = LoadErrorSeverity::for_spawn_failure(&e);
                self.fail_load(model_id, &e, sev, load_started).await;
                return Err(e);
            }
        };

        let first_spec_mode = engine.spec_mode;

        if let Err(e) = self.wait_slot_health(model_id, port, &mut engine).await {
            warn!(model_id, port, error = %e, "Engine health check failed — cleaning up orphan");
            let _ = self.adapter.stop(&mut engine).await;
            let elapsed = load_started.elapsed();

            if retries_with_spec_off(first_spec_mode, elapsed, &e) {
                engine = self
                    .try_speculative_retry(
                        model_id,
                        &model_dir,
                        port,
                        role,
                        &mut plan,
                        &e,
                        first_spec_mode,
                        elapsed,
                        load_started,
                    )
                    .await?;
            } else {
                let sev = LoadErrorSeverity::for_health_failure(&e);
                self.fail_load(model_id, &e, sev, load_started).await;
                return Err(e);
            }
        }

        let mut measured_gb = 0.0;
        if on_gpu {
            measured_gb = probed_now - self.probed_free_gb(&profile);
            let key = crate::engine::calibration::signature(
                model_id,
                cal_ctx,
                engine.spec_mode,
                role,
                plan.footprint.weights_gb,
            );
            self.calibration.record(key, measured_gb);
        }

        let footprint_gb = plan.footprint.effective_total_gb();
        let ram_gb = if on_gpu {
            crate::hardware::vram::host_ram_share_gb(footprint_gb, ngl)
        } else {
            footprint_gb
        };
        self.active_slots.insert(
            model_id.to_string(),
            ActiveSlot {
                engine,
                port,
                last_accessed: keepalive::now_secs(),
                keep_alive,
                size_bytes,
                gpu_gb: (footprint_gb - ram_gb).max(measured_gb),
                ram_gb,
                status: EngineStatus::Ready,
                role,
                inflight: Arc::new(AtomicU32::new(0)),
            },
        );

        {
            let mut state = self.state.write().await;
            if let Some(slot) = state.running_models.get_mut(model_id) {
                slot.status = EngineStatus::Ready;
                if let Some(gb) = crate::hardware::vram::plausible_gpu_gb(
                    measured_gb,
                    plan.footprint.weights_gb,
                    ngl,
                ) {
                    slot.vram_est_gb = gb;
                }
            }
            state.clear_error(model_id);
        }
        if on_gpu && ngl > 0 && fell_back_to_cpu(&self.logs_dir, model_id) {
            let warning = anyhow::anyhow!(
                "The model runs on the CPU and is slow: the engine found no usable GPU, although this machine has one. \
                 Check the GPU driver, then unload the model and load it again."
            );
            warn!(model_id, "{warning}");
            self.record_load_failure(model_id, &warning, LoadErrorSeverity::EngineBug)
                .await;
        }

        self.notify().await;
        crate::server::metrics::observe_model_load(
            model_id,
            true,
            load_started.elapsed().as_secs_f64(),
        );
        self.sync_active_models_gauge();

        let inflight = self
            .active_slots
            .get(model_id)
            .map(|s| s.inflight.clone())
            .unwrap_or_else(|| Arc::new(AtomicU32::new(0)));
        if for_request {
            inflight.fetch_add(1, Ordering::Relaxed);
        }
        Ok(ModelHandle { port, inflight })
    }
}

// ── Residency impl ────────────────────────────────────────────────────────────

impl Residency for ProcessPoolResidency {
    fn kind(&self) -> ResidencyKind {
        ResidencyKind::ProcessPool
    }

    async fn ensure_model(
        &mut self,
        model_id: &str,
        keep_alive_override: Option<KeepAlive>,
        for_request: bool,
    ) -> Result<ModelHandle> {
        self.ensure_model_inner(model_id, keep_alive_override, for_request)
            .await
    }

    async fn unload_model(&mut self, model_id: &str) {
        if let Some(mut slot) = self.active_slots.remove(model_id) {
            let _ = self.stop_slot(&mut slot).await;
            self.state.write().await.running_models.remove(model_id);
            self.sync_active_models_gauge();
            self.notify().await;
        }
    }

    async fn unload_all(&mut self) {
        let slots: Vec<_> = self.active_slots.drain().map(|(_, v)| v).collect();
        for mut slot in slots {
            let _ = self.stop_slot(&mut slot).await;
        }
        self.state.write().await.running_models.clear();
        self.sync_active_models_gauge();
        self.notify().await;
    }

    /// Periodic heartbeat: reap crashed engines, sweep TTL-expired slots,
    /// evict stale error entries, and broadcast the updated state.
    async fn heartbeat_tick(&mut self) {
        // ── crash reap ────────────────────────────────────────────────────────
        // Detect engine processes that exited without going through stop_slot
        // (crash, OOM killer, external kill). Without this the UI keeps showing
        // "loaded" slots whose ports are dead.
        let mut crashed = Vec::new();
        for (id, slot) in self.active_slots.iter_mut() {
            if let Ok(Some(status)) = slot.engine.process.try_wait() {
                warn!(model_id = %id, ?status, "Engine process exited unexpectedly — removing slot");
                crashed.push(id.clone());
            }
        }
        for id in crashed {
            if let Some(slot) = self.active_slots.remove(&id) {
                let pid_file = self
                    .data_dir
                    .join("engines")
                    .join(format!("{}_{}.pid", self.config.id, slot.port));
                let _ = std::fs::remove_file(pid_file);
                self.state.write().await.running_models.remove(&id);
                // §1.3: crash reap evicts a slot outside the normal
                // load/unload paths — without this the gauge kept reporting
                // a dead model as "active" (see helper doc comment above).
                self.sync_active_models_gauge();
            }
        }

        // ── TTL sweep ─────────────────────────────────────────────────────────
        // oMLX in ProcessPool mode (LMFORGE_OMLX_SHARED=0 fallback) is exempt
        // from LMForge TTL eviction: the shared-server architecture means oMLX
        // owns LRU/TTL internally. Under ProcessPool this causes slot
        // accumulation, but that is acceptable for a debug/fallback path only.
        // SharedServerResidency (the default) handles oMLX lifecycle correctly.
        let now = keepalive::now_secs();
        let mut to_evict = Vec::new();
        for (id, slot) in self.active_slots.iter() {
            if slot
                .keep_alive
                .has_expired(now.saturating_sub(slot.last_accessed))
                && self.config.id != "omlx"
                && slot.inflight.load(Ordering::Relaxed) == 0
            {
                to_evict.push(id.clone());
            }
        }

        for id in to_evict {
            info!("TTL expired for {}, unloading...", id);
            if let Some(mut slot) = self.active_slots.remove(&id) {
                let _ = self.stop_slot(&mut slot).await;
                let mut state = self.state.write().await;
                state.running_models.remove(&id);
                // §1.3: the TTL sweep is the other silent eviction path — see
                // helper doc comment above.
                self.sync_active_models_gauge();
            }
        }

        // ── idle_secs refresh ─────────────────────────────────────────────────
        {
            let mut state = self.state.write().await;
            for (id, slot) in self.active_slots.iter() {
                if let Some(ms) = state.running_models.get_mut(id) {
                    ms.idle_secs = now.saturating_sub(slot.last_accessed);
                }
            }

            // Evict stale last_errors entries to avoid noise from one-off
            // cold-load failures that never recover.
            let ttl = crate::engine::manager::last_error_ttl_secs();
            if ttl > 0 && !state.last_errors.is_empty() {
                let now_ts = chrono::Utc::now().timestamp();
                state.last_errors.retain(|_, e| {
                    match chrono::DateTime::parse_from_rfc3339(&e.at) {
                        Ok(at) => now_ts - at.timestamp() < ttl,
                        Err(_) => true,
                    }
                });
            }
        }
        self.notify().await;
    }

    fn state(&self) -> Arc<RwLock<EngineState>> {
        Arc::clone(&self.state)
    }
}

// ── OS-level orphan helpers ───────────────────────────────────────────────────

/// Whether a failed health wait gets the S-2.8 retry with speculative
/// decoding off: only for an early crash (< 5 s) with spec-dec on, and never
/// for a typed load error such as a missing shared library, which spec-dec did
/// not cause and which would otherwise record a working draft pair as broken.
fn retries_with_spec_off(
    spec_mode: crate::engine::speculative::SpecMode,
    elapsed: std::time::Duration,
    err: &anyhow::Error,
) -> bool {
    spec_mode != crate::engine::speculative::SpecMode::Off
        && elapsed < std::time::Duration::from_secs(5)
        && err
            .downcast_ref::<crate::engine::adapter::EngineLoadError>()
            .is_none()
}

/// How long an early-exit check waits for the stderr tee task to flush.
const STDERR_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Exit status the dynamic loader uses when a `NEEDED` library is missing.
const LOADER_EXIT_CODE: i32 = 127;

/// Error for an engine that exited before passing its health check.
///
/// A loader failure (exit 127 plus the loader's `error while loading shared
/// libraries` line) becomes [`EngineLoadError::MissingSharedLibrary`] with the
/// distro-specific fix, so it is reported as `user_error` (ADR-003). Any other
/// exit carries the last stderr line, which is where llama.cpp prints its
/// fatal cause.
///
/// [`EngineLoadError::MissingSharedLibrary`]: crate::engine::adapter::EngineLoadError::MissingSharedLibrary
fn early_exit_error(
    model_id: &str,
    exit_code: Option<i32>,
    port: u16,
    stderr_tail: Option<&str>,
    os_release: Option<&str>,
) -> anyhow::Error {
    use crate::engine::shared_libs;
    let tail = stderr_tail.unwrap_or("");
    if exit_code == Some(LOADER_EXIT_CODE)
        && let Some(library) = shared_libs::loader_missing_library(tail)
    {
        let fix = shared_libs::install_hint(&library, os_release);
        return crate::engine::adapter::EngineLoadError::MissingSharedLibrary {
            message: format!(
                "Engine cannot start: shared library {library} is missing on this host. \
                 Fix: {fix}, then retry. `lmforge doctor` lists every missing library."
            ),
            library,
        }
        .into();
    }
    let log =
        crate::logging::rotation::engine_log_path(std::path::Path::new(""), model_id, "stderr");
    match shared_libs::last_meaningful_line(tail) {
        Some(line) => anyhow::anyhow!(
            "Engine process exited before health-check passed (exit={exit_code:?}, \
             port={port}): {line}"
        ),
        None => anyhow::anyhow!(
            "Engine process exited before health-check passed (exit={exit_code:?}, \
             port={port}). Check {} in the logs directory.",
            log.display()
        ),
    }
}

/// llama-server only warns when it ignores `--gpu-layers`, for example because the
/// driver does not answer, and then serves the model from the CPU.
fn fell_back_to_cpu(logs_dir: &std::path::Path, model_id: &str) -> bool {
    crate::logging::rotation::read_stderr_tail_with_limits(
        logs_dir,
        model_id,
        usize::MAX,
        usize::MAX,
    )
    .is_some_and(|log| log.contains("no usable GPU found"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::adapter::ActiveEngine;
    use crate::engine::adapters::omlx::OmlxAdapter;
    use crate::engine::registry::EngineConfig;

    /// A process that has already exited by the time the caller checks it —
    /// stands in for a crashed/finished engine without needing a real one.
    ///
    /// Must `.await` on the *same* tokio runtime the test runs on — driving a
    /// `tokio::process::Child`'s IO/reactor registration from a foreign
    /// executor (e.g. `futures::executor::block_on`) deadlocks.
    async fn spawn_exited_child() -> tokio::process::Child {
        #[cfg(unix)]
        let mut cmd = tokio::process::Command::new("true");
        #[cfg(windows)]
        let mut cmd = {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "exit 0"]);
            c
        };
        let mut child = cmd.spawn().expect("failed to spawn helper process");
        // Wait for exit so `try_wait()` deterministically observes it as
        // finished instead of racing the OS reaper.
        let _ = child.wait().await;
        child
    }

    fn test_slot(
        child: tokio::process::Child,
        keep_alive: KeepAlive,
        last_accessed: u64,
    ) -> ActiveSlot {
        ActiveSlot {
            engine: ActiveEngine {
                process: child,
                model_id: "test-model".to_string(),
                spec_observer: None,
                spec_mode: crate::engine::speculative::SpecMode::default(),
                stderr_drained: None,
            },
            port: 55123,
            last_accessed,
            keep_alive,
            size_bytes: 0,
            gpu_gb: 0.0,
            ram_gb: 0.0,
            status: EngineStatus::Ready,
            role: ModelRole::Chat,
            inflight: Arc::new(AtomicU32::new(0)),
        }
    }

    /// Build a pool with a non-"omlx" engine id (TTL sweep only exempts the
    /// literal "omlx" engine id — see the sweep's comment above) so both
    /// eviction paths under test actually run. Returns the backing `TempDir`
    /// too so it isn't deleted out from under `data_dir`/`models_dir` before
    /// the test finishes.
    fn test_pool() -> (ProcessPoolResidency, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let (status_tx, _rx) = tokio::sync::broadcast::channel(4);
        let pool = ProcessPoolResidency::new(
            EngineConfig {
                id: "llamacpp".to_string(),
                ..Default::default()
            },
            EngineAdapterInstance::Omlx(OmlxAdapter::default()),
            50000,
            tmp.path().to_path_buf(),
            tmp.path().join("models"),
            keepalive::DEFAULT,
            4,
            MemoryLimits::default(),
            status_tx,
        );
        (pool, tmp)
    }

    fn profile(
        gpu_vendor: crate::hardware::probe::GpuVendor,
        unified_mem: bool,
    ) -> crate::hardware::probe::HardwareProfile {
        crate::hardware::probe::HardwareProfile {
            gpu_vendor,
            unified_mem,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn loaded_models_count_against_the_limit_of_the_memory_they_are_in() {
        use crate::hardware::probe::GpuVendor;
        let (mut pool, _tmp) = test_pool();
        // Partly offloaded: 6 GB on the GPU, 2 GB in system memory.
        let mut slot = test_slot(spawn_exited_child().await, KeepAlive::Forever, 0);
        (slot.gpu_gb, slot.ram_gb) = (6.0, 2.0);
        pool.active_slots.insert("m".to_string(), slot);
        let discrete = profile(GpuVendor::Nvidia, false);
        let unified = profile(GpuVendor::Apple, true);
        let cpu = profile(GpuVendor::None, false);

        for p in [&discrete, &unified, &cpu] {
            assert_eq!(pool.within_limits(p, 20.0), 20.0, "no limit is set");
        }

        pool.limits.gpu_gb = Some(10.0);
        assert_eq!(pool.within_limits(&discrete, 20.0), 4.0);
        assert_eq!(pool.within_limits(&unified, 20.0), 4.0);
        assert_eq!(pool.within_limits(&cpu, 20.0), 20.0);
        assert_eq!(pool.within_limits(&discrete, 1.0), 1.0, "never raises");

        pool.limits = MemoryLimits {
            gpu_gb: None,
            system_gb: Some(9.0),
        };
        assert_eq!(pool.within_limits(&discrete, 20.0), 20.0);
        assert_eq!(pool.within_limits(&unified, 20.0), 1.0, "one memory");
        assert_eq!(pool.within_limits(&cpu, 20.0), 7.0);
    }

    fn chat_plan(ctx_fitted: bool) -> crate::engine::adapter::LoadPlan {
        crate::engine::adapter::LoadPlan {
            footprint: crate::hardware::vram::VramFootprint {
                spec_gb: 0.5,
                ..crate::hardware::vram::VramFootprint::from_size_bytes(0)
            },
            spec: crate::engine::speculative::SpecResolved::off("test"),
            runtime: crate::engine::adapters::llamacpp::RuntimePlan {
                ctx_fitted,
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_limit_tells_the_engine_how_much_to_leave_free() {
        use crate::hardware::probe::GpuVendor::{Apple, Nvidia};
        let target = |probed, allowed, fitted| {
            ProcessPoolResidency::fit_target_mib(probed, allowed, Apple, &chat_plan(fitted))
        };
        assert_eq!(target(15.0, 6.0, true), Some(9728), "9 GB and spec's 0.5");
        assert_eq!(
            ProcessPoolResidency::fit_target_mib(15.0, 6.0, Nvidia, &chat_plan(true)),
            Some(10240),
            "and the 0.5 that the probe leaves out"
        );
        assert_eq!(target(6.2, 6.0, true), Some(1024), "not below the default");
        assert_eq!(target(6.0, 6.0, true), None, "nothing is held back");
        assert_eq!(target(15.0, 6.0, false), None, "the context is fixed");
    }

    #[test]
    fn a_draft_model_is_not_used_when_it_would_break_the_limit() {
        use crate::engine::speculative::SpecMode;
        let (mut pool, _tmp) = test_pool();
        let planned = |pool: &ProcessPoolResidency, mode, ctx_fitted| {
            let mut plan = chat_plan(ctx_fitted);
            plan.spec.mode = mode;
            let limited = pool.plan_within_limits(false, &mut plan);
            (limited, plan.spec.mode, plan.footprint.spec_gb)
        };
        let draft = SpecMode::DraftModel;
        assert_eq!(planned(&pool, draft, true), (false, draft, 0.5));
        pool.limits.system_gb = Some(6.0);
        assert_eq!(
            planned(&pool, draft, true),
            (false, draft, 0.5),
            "not the GPU"
        );
        assert!(
            pool.plan_within_limits(true, &mut chat_plan(true)),
            "one memory"
        );
        pool.limits.gpu_gb = Some(6.0);
        assert_eq!(planned(&pool, draft, true), (true, SpecMode::Off, 0.0));
        let mtp = SpecMode::Mtp;
        assert_eq!(planned(&pool, mtp, true), (true, mtp, 0.5), "in the plan");
        assert_eq!(planned(&pool, draft, false), (false, draft, 0.5));
    }

    #[tokio::test]
    async fn an_idle_model_is_unloaded_to_stay_below_the_limit() {
        let (mut pool, _tmp) = test_pool();
        // Both kinds of memory, so that the result is the same on any machine.
        pool.limits = MemoryLimits {
            gpu_gb: Some(0.02),
            system_gb: Some(0.02),
        };
        let mut slot = test_slot(spawn_exited_child().await, KeepAlive::Forever, 0);
        (slot.gpu_gb, slot.ram_gb) = (0.015, 0.015);
        pool.active_slots.insert("m".to_string(), slot);

        pool.evict_for_memory(0.01).await.unwrap();
        assert!(pool.active_slots.is_empty());
    }

    const LOADER_LINE: &str = "/opt/lmforge/llama-server: error while loading shared libraries: \
                               libgomp.so.1: cannot open shared object file: No such file or directory";
    const UBUNTU: &str = "ID=ubuntu\nID_LIKE=debian\n";

    #[test]
    fn early_exit_with_loader_error_is_a_typed_missing_library() {
        let err = early_exit_error("m", Some(127), 11431, Some(LOADER_LINE), Some(UBUNTU));
        match err.downcast_ref::<crate::engine::adapter::EngineLoadError>() {
            Some(crate::engine::adapter::EngineLoadError::MissingSharedLibrary {
                library,
                message,
            }) => {
                assert_eq!(library, "libgomp.so.1");
                assert!(message.contains("sudo apt install libgomp1"), "{message}");
            }
            other => panic!("expected MissingSharedLibrary, got {other:?}"),
        }
        assert_eq!(
            LoadErrorSeverity::for_health_failure(&err),
            LoadErrorSeverity::UserError
        );
    }

    #[test]
    fn spec_off_retry_only_for_an_untyped_early_crash_with_spec_on() {
        use crate::engine::speculative::SpecMode;
        let fast = std::time::Duration::from_millis(800);
        let slow = std::time::Duration::from_secs(30);
        let crash = anyhow::anyhow!("Engine process exited before health-check passed");
        let missing_lib = early_exit_error("m", Some(127), 11431, Some(LOADER_LINE), Some(UBUNTU));
        assert!(retries_with_spec_off(SpecMode::DraftModel, fast, &crash));
        assert!(!retries_with_spec_off(
            SpecMode::DraftModel,
            fast,
            &missing_lib
        ));
        assert!(!retries_with_spec_off(SpecMode::DraftModel, slow, &crash));
        assert!(!retries_with_spec_off(SpecMode::Off, fast, &crash));
    }

    #[test]
    fn loader_line_from_an_earlier_run_does_not_classify_a_non_127_exit() {
        // The log is appended across spawns: only exit 127 proves the loader
        // line belongs to this run.
        let err = early_exit_error("m", Some(1), 11431, Some(LOADER_LINE), Some(UBUNTU));
        assert!(
            err.downcast_ref::<crate::engine::adapter::EngineLoadError>()
                .is_none()
        );
        assert_eq!(
            LoadErrorSeverity::for_health_failure(&err),
            LoadErrorSeverity::Transient
        );
    }

    #[test]
    fn early_exit_message_carries_the_last_stderr_line() {
        let tail = "llama_model_load: loading\nerror: \"model\" file is truncated\n";
        let msg = early_exit_error("m", Some(1), 11431, Some(tail), None).to_string();
        assert!(
            msg.ends_with("(exit=Some(1), port=11431): error: \"model\" file is truncated"),
            "{msg}"
        );
    }

    #[test]
    fn early_exit_without_stderr_points_at_the_log_file() {
        let msg = early_exit_error("qwen3:8b:4bit", None, 11431, None, None).to_string();
        assert!(msg.contains("engine-qwen3_8b_4bit.stderr.log"), "{msg}");
    }

    /// Runs a fake engine through the real stderr tee and health wait: it
    /// prints a loader failure and exits 127, as llama-server does on a host
    /// without libgomp1.
    #[cfg(unix)]
    async fn early_exit_through_health_wait(script: &str) -> anyhow::Error {
        let (pool, _tmp) = test_pool();
        let model_id = "fake:1b:4bit";
        let log = crate::logging::rotation::prepare_engine_log(&pool.logs_dir, model_id, "stderr")
            .unwrap();
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", script])
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let tee = tokio::spawn(crate::engine::adapters::llamacpp::stderr_tee_task(
            child.stderr.take().unwrap(),
            log,
            crate::engine::spec_observer::SpecObserver::new(),
            crate::engine::throughput::ThroughputObserver::new(model_id, true),
            model_id.to_string(),
        ));
        // Exit first so the health loop's first poll observes it.
        let _ = child.wait().await;
        let mut engine = ActiveEngine {
            process: child,
            model_id: model_id.to_string(),
            spec_observer: None,
            spec_mode: crate::engine::speculative::SpecMode::Off,
            stderr_drained: Some(tee),
        };
        pool.wait_slot_health(model_id, 1, &mut engine)
            .await
            .expect_err("an exited engine must fail the health wait")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn health_wait_reports_missing_library_when_engine_exits_127() {
        let err =
            early_exit_through_health_wait(&format!("echo '{LOADER_LINE}' >&2; exit 127")).await;
        assert!(
            matches!(
                err.downcast_ref::<crate::engine::adapter::EngineLoadError>(),
                Some(crate::engine::adapter::EngineLoadError::MissingSharedLibrary { library, .. })
                    if library == "libgomp.so.1"
            ),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn health_wait_reports_last_stderr_line_when_engine_exits_early() {
        let err = early_exit_through_health_wait(
            "echo 'main: build info' >&2; echo 'error: unknown model architecture' >&2; exit 1",
        )
        .await;
        assert!(
            err.to_string()
                .ends_with("): error: unknown model architecture"),
            "{err}"
        );
    }

    /// Parse the `lmforge_active_models` gauge value out of a rendered
    /// Prometheus text body.
    fn parse_active_models_gauge(text: &str) -> u64 {
        text.lines()
            .find(|l| l.starts_with(crate::server::metrics::names::ACTIVE_MODELS))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| v as u64)
            .unwrap_or(0)
    }

    /// QUALITY-PLAN-2026-09 §1.3 — TTL sweep must sync the gauge.
    ///
    /// Uses a **local** recorder (`metrics::set_default_local_recorder`)
    /// scoped to this test's thread rather than `crate::server::metrics::init()`
    /// + the global `PrometheusHandle`: the latter is a process-wide
    /// `OnceLock` shared by every test in this binary (including
    /// `server::metrics::tests::handler_returns_text_when_recorder_installed`),
    /// and racing multiple first-time `init()` callers is a real, observed
    /// flake — the underlying `metrics::set_global_recorder` can only
    /// succeed once per process, so whichever test calls it second silently
    /// gets no recorder. A local recorder is exactly what the `metrics` crate
    /// docs recommend for this (single-threaded-runtime async test) case and
    /// sidesteps the shared global state entirely.
    #[tokio::test]
    async fn heartbeat_tick_ttl_sweep_updates_active_models_gauge() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (mut pool, _tmp) = test_pool();

        // last_accessed far enough in the past that a keep_alive of 1 s has
        // elapsed; the process itself is alive (not crash-reaped) so only
        // the TTL path removes it.
        let now = keepalive::now_secs();
        let slot = test_slot(
            spawn_exited_child().await,
            KeepAlive::Seconds(1),
            now.saturating_sub(3600),
        );
        pool.active_slots.insert("test-model".to_string(), slot);
        pool.sync_active_models_gauge(); // seed the gauge at 1, like a real load would

        assert_eq!(parse_active_models_gauge(&handle.render()), 1);

        pool.heartbeat_tick().await;

        assert_eq!(
            pool.active_slots.len(),
            0,
            "TTL-expired slot should have been evicted"
        );
        assert_eq!(
            parse_active_models_gauge(&handle.render()),
            0,
            "gauge must reflect the post-TTL-sweep slot count, not the stale pre-sweep value"
        );
    }

    /// QUALITY-PLAN-2026-09 §1.3 — crash reap must sync the gauge.
    /// See the local-recorder rationale on the TTL-sweep test above.
    #[tokio::test]
    async fn heartbeat_tick_crash_reap_updates_active_models_gauge() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (mut pool, _tmp) = test_pool();

        // Kept forever, so the TTL sweep never fires: only the crash reap does.
        let now = keepalive::now_secs();
        let slot = test_slot(spawn_exited_child().await, KeepAlive::Forever, now);
        pool.active_slots.insert("test-model".to_string(), slot);
        pool.sync_active_models_gauge();

        assert_eq!(parse_active_models_gauge(&handle.render()), 1);

        pool.heartbeat_tick().await;

        assert_eq!(
            pool.active_slots.len(),
            0,
            "crashed slot (already-exited process) should have been reaped"
        );
        assert_eq!(
            parse_active_models_gauge(&handle.render()),
            0,
            "gauge must reflect the post-crash-reap slot count"
        );
    }

    #[test]
    fn a_model_the_engine_serves_from_the_cpu_is_noticed_for_this_start_only() {
        let logs = tempfile::tempdir().unwrap();
        let log = crate::logging::rotation::engine_log_path(logs.path(), "m", "stderr");
        assert!(!fell_back_to_cpu(logs.path(), "m"));
        let warned = "[lmforge] engine start 1\nwarning: no usable GPU found, --gpu-layers option will be ignored\n";
        std::fs::write(&log, format!("{warned}{}", "more\n".repeat(100))).unwrap();
        assert!(fell_back_to_cpu(logs.path(), "m"));
        std::fs::write(
            &log,
            format!("{warned}[lmforge] engine start 2\nmain: fine\n"),
        )
        .unwrap();
        assert!(!fell_back_to_cpu(logs.path(), "m"));
    }
}
