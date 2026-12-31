use anyhow::{Context, Result};
use tracing::{info, warn};

use crate::config::LmForgeConfig;
use crate::engine;
use crate::engine::keepalive::{self, KeepAlive};
use crate::server::tls;

/// All knobs for `lmforge start`. Grouped into a struct so we don't have to
/// thread eight positional arguments through `dispatch` → `start::run` →
/// Tauri embed; new flags drop in without churning every call site.
#[derive(Debug, Default, Clone)]
pub struct StartOptions {
    /// Model to load on startup (warm-pull).
    pub model: Option<String>,
    /// HTTP API port override.
    pub port: Option<u16>,
    /// Bind address override.
    pub bind: Option<String>,
    /// Run in foreground (default is daemon mode).
    pub foreground: bool,
    /// Force a specific engine id (`sglang`, `vllm`, …). When `None` the
    /// registry's tier-aware auto-selection runs as usual.
    pub engine: Option<String>,
    /// Skip the interactive prompt when `engine` is in the experimental tier.
    pub yes_experimental: bool,
}

/// `lmforge start` — Start the inference engine and API server
///
/// `external_status_tx`: when running embedded inside Tauri, the caller provides
/// a broadcast::Sender so it can subscribe a receiver for Tauri IPC event bridging.
/// When `None` (standalone CLI / daemon mode), an internal channel is created.
pub async fn run(
    config: &LmForgeConfig,
    opts: StartOptions,
    external_status_tx: Option<tokio::sync::broadcast::Sender<crate::engine::manager::EngineState>>,
) -> Result<()> {
    // Daemon mode (default): spawn a detached `start --foreground` child and exit
    // once /health responds. Tauri embed passes `external_status_tx` and always runs
    // in-process; service units invoke `--foreground` directly.
    if !opts.foreground && external_status_tx.is_none() {
        let api_port = opts.port.unwrap_or(config.port);
        let bind_addr = opts
            .bind
            .clone()
            .or_else(|| std::env::var("LMFORGE_BIND").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| config.bind_address.clone());
        return spawn_detached_daemon(config, api_port, &bind_addr).await;
    }

    let StartOptions {
        model,
        port,
        bind,
        foreground: _foreground,
        engine: engine_override,
        yes_experimental,
    } = opts;
    // Precedence: CLI flag > LMFORGE_BIND env > config.bind_address.
    // Env override exists primarily for containerised deployments where the
    // image cannot ship a custom config.toml.
    let bind_addr = bind
        .or_else(|| std::env::var("LMFORGE_BIND").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| config.bind_address.clone());
    let api_port = port.unwrap_or(config.port);
    // Same precedence model for the keys. CLI has no flag for them
    // (security: no shell history), so this is env > config.
    let (api_key, admin_key) = config.keys();
    let keys = crate::server::auth::Keys::new(api_key, admin_key);
    let engine_port = resolve_engine_port(api_port)?;
    let data_dir = config.data_dir();
    let models_dir = config.models_dir();

    info!(port = api_port, bind = %bind_addr, "Starting LMForge...");

    // ── Idempotency guard ─────────────────────────────────────────────────────
    // If a daemon is already responding on this port, exit cleanly.
    // This makes `lmforge start` safe to call unconditionally from consumer apps,
    // install scripts, and alongside a running system service.
    if is_daemon_running(api_port).await {
        println!(
            "✓ LMForge already running at http://{}:{}",
            bind_addr, api_port
        );
        println!("  Use `lmforge status` to see running models.");
        return Ok(());
    }

    let limits = config.resources.memory_limits()?;
    let keep_alive = KeepAlive::parse(&config.orchestrator.keep_alive).unwrap_or_else(|| {
        warn!(
            value = %config.orchestrator.keep_alive,
            "orchestrator.keep_alive is not a duration such as \"5m\"; using 5 minutes"
        );
        keepalive::DEFAULT
    });
    for note in crate::config::ignored_settings(config, std::env::current_dir().ok().as_deref()) {
        warn!("{note}");
        println!("⚠ {note}");
    }

    // 1. Ensure data directory exists
    std::fs::create_dir_all(data_dir.join("engines"))?;
    std::fs::create_dir_all(&models_dir)?;
    std::fs::create_dir_all(data_dir.join("logs"))?;

    // 1a. Pending migration manifest (written by POST /lf/storage/apply).
    //     Must run after dirs exist but before any model-index access.
    //     - Scan/None drain synchronously here (fast index rebuild).
    //     - Repull is deferred to a background task spawned after the API binds,
    //       so large re-downloads never block startup / the UI restart health poll.
    let mut pending_repull: Option<crate::model::migration::PendingMigration> = None;
    if let Ok(Some(manifest)) = crate::model::migration::PendingMigration::load() {
        if manifest.intent == crate::model::migration::MigrationIntent::Repull {
            info!(
                queued = manifest.repull_queue.len(),
                failed = manifest.failed.len(),
                "Pending re-pull migration found — deferring to background task"
            );
            pending_repull = Some(manifest);
        } else {
            info!("Pending migration manifest found — executing startup drain...");
            execute_migration_drain(&manifest, config).await;
            if let Err(e) = crate::model::migration::PendingMigration::clear() {
                warn!(error = %e, "Failed to clear pending-migration.json after drain");
            }
        }
    }

    // Models without an index: installed again, or a folder shared with another machine.
    match crate::cli::models::scan_if_index_is_empty(config) {
        Ok(0) => {}
        Ok(found) => info!(
            found,
            "The model index was empty; indexed the models folder"
        ),
        Err(e) => warn!(error = %e, "Could not index the models folder (continuing startup)"),
    }

    // 1b. Self-healing capability re-detection. Capabilities are persisted in
    //     models.json and served verbatim (GET /lf/model/list never re-detects),
    //     so a detector fix in a new build only reaches models pulled by an older
    //     build after a re-detect. When the persisted `caps_detector_version` is
    //     behind the current detector, re-detect every model's capabilities in
    //     place — weights untouched — so fixes land without a manual
    //     `lmforge models scan`. Runs before the API binds so the first
    //     /lf/model/list already reflects the healed caps. Non-fatal on error.
    match crate::cli::models::heal_capabilities_if_stale(&data_dir, &models_dir) {
        Ok(true) => info!("Model capability index self-healed to current detector"),
        Ok(false) => {}
        Err(e) => warn!(error = %e, "Capability self-heal skipped (continuing startup)"),
    }
    if let Some(notice) = crate::cli::models::mixed_folders_notice(config) {
        warn!("{notice}");
        println!("⚠ {notice}");
    }

    // 2. Proactive startup cleanup — kill any stale LMForge or engine processes
    //    and verify both ports are free BEFORE we do anything expensive.
    //    This must happen before hardware probe, engine spawn, or model load.
    startup_cleanup(&data_dir, &models_dir, api_port, engine_port).await?;

    // 3. Load or probe hardware
    let profile = if data_dir.join("hardware.json").exists() {
        let json = std::fs::read_to_string(data_dir.join("hardware.json"))?;
        let mut profile: crate::hardware::probe::HardwareProfile = serde_json::from_str(&json)?;
        let recorded_gb = profile.total_ram_gb;
        if crate::hardware::state::refresh_ram(&mut profile) {
            info!(
                recorded_gb,
                now_gb = profile.total_ram_gb,
                "The amount of RAM has changed; updating hardware.json"
            );
            let json = serde_json::to_string_pretty(&profile)?;
            if let Err(e) = std::fs::write(data_dir.join("hardware.json"), json) {
                warn!(error = %e, "Could not update hardware.json");
            }
        }
        profile
    } else {
        println!("⚙ First run — detecting hardware...");
        let profile = crate::hardware::detect()?;
        let json = serde_json::to_string_pretty(&profile)?;
        std::fs::write(data_dir.join("hardware.json"), &json)?;
        profile
    };

    // 4. Select engine — either auto (tier-aware, hardware-gated) or forced
    //    via `--engine <id>`. Forced selection still enforces hardware gates,
    //    but bypasses the tier filter that normally hides experimental engines.
    let user_engines = data_dir.join("engines.toml");
    let registry = engine::EngineRegistry::load(if user_engines.exists() {
        Some(user_engines.as_path())
    } else {
        None
    })?;
    let engine_config = match engine_override.as_deref() {
        Some(id) => {
            let cfg = registry.select_explicit(id, &profile)?.clone();
            confirm_experimental_engine(&cfg, yes_experimental)?;
            // Soft caveats (single-GPU vLLM, NVFP4-on-sm120, etc.). These are
            // printed once at start-time so users running `--engine vllm` see
            // them even if they skipped `engine install` interactivity.
            crate::cli::engine::print_soft_caveats(&cfg, &profile);
            cfg
        }
        None => registry.select(&profile)?.clone(),
    };

    // 5. Check engine is installed (variant tree for llamacpp, legacy path otherwise)
    let binary_override = engine::adapters::llamacpp::binary_override();
    if !engine_is_ready(
        &engine_config,
        &profile,
        &data_dir,
        binary_override.as_deref(),
    ) {
        println!("⚙ Engine not installed, running installer...");
        engine::installer::install(&engine_config, &profile, &data_dir).await?;
    }

    // 6. (Optional) validate model if --model was passed
    if let Some(ref m) = model {
        // Verify the model exists in the index before starting so we fail fast
        let idx = crate::model::index::ModelIndex::load(&data_dir, &models_dir).unwrap_or_default();
        if idx.get(m).is_none() {
            anyhow::bail!(
                "Model '{}' not found. Pull it first with:\n  lmforge pull {}",
                m,
                m
            );
        }
    };

    // 7. Write PID file
    engine::daemon::write_pid_file(&data_dir)?;

    let (status_tx, _status_rx0) = match external_status_tx {
        Some(tx) => {
            // Tauri embed mode — use the externally-provided sender so lib.rs
            // can subscribe and bridge state changes to app_handle.emit().
            let _dummy_rx = tx.subscribe(); // keep channel alive
            (tx, None)
        }
        None => {
            // Standalone CLI mode — create our own channel.
            let (tx, rx) =
                tokio::sync::broadcast::channel::<crate::engine::manager::EngineState>(16);
            (tx, Some(rx))
        }
    };

    // 8. Extract the specialized adapter and start the unified manager constraint
    let adapter = engine::EngineRegistry::create_adapter(&engine_config, config.config_path())?;
    let shared_adapter = std::sync::Arc::new(adapter.clone());
    let mut manager = engine::EngineManager::new(
        engine_config.clone(),
        adapter,
        engine_port,
        data_dir.clone(),
        models_dir.clone(),
        keep_alive,
        config.orchestrator.max_loaded_models,
        limits,
        status_tx.clone(),
    );

    println!(
        "⚙ Starting {} v{} Orchestrator...",
        engine_config.name, engine_config.version
    );
    manager.start().await?;

    // 10. Start Orchestrator Control Channel
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(32);

    let state = manager.state();
    let shutdown_state = state.clone();
    let shutdown_tx = cmd_tx.clone();
    let residency_kind = manager.residency_kind();
    let pull_in_flight = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    println!("\n✓ LMForge Orchestrator ready");
    println!(
        "  Engine:  {} v{}",
        engine_config.name, engine_config.version
    );
    println!(
        "  Mode:    Multi-model (keep_alive={})",
        config.orchestrator.keep_alive
    );
    println!("  API:     http://{}:{}", bind_addr, api_port);
    println!("  Health:  http://{}:{}/health", bind_addr, api_port);
    println!("\n  Press Ctrl+C to stop.\n");

    // Spawn orchestration supervision in background
    let supervise_handle = tokio::spawn(async move {
        manager.supervise(cmd_rx).await;
    });

    // 11. Start API server
    let app_state = crate::server::AppState {
        engine_state: state,
        engine_config: engine_config.clone(),
        residency_kind,
        adapter: shared_adapter,
        data_dir: data_dir.clone(),
        models_dir: models_dir.clone(),
        memory_limits: limits,
        api_key_set: keys.has_api_key(),
        admin_key_set: keys.has_admin_key(),
        bind_address: bind_addr.clone(),
        config: std::sync::Arc::new(tokio::sync::RwLock::new(config.clone())),
        command_tx: cmd_tx.clone(),
        status_tx,
        pull_in_flight,
        active_pull: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        migration_status: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        migration_cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    // Install the Prometheus recorder before the router is built so the
    // /metrics endpoint has descriptors already registered.
    crate::server::metrics::init();

    // Build auth policy + emit a startup warning when the daemon is exposed
    // beyond loopback without any auth coverage.
    let has_any_key = keys.has_api_key() || keys.has_admin_key();
    if keys.are_equal() {
        warn!(
            "admin_key and api_key are the same, so whoever has the API key can manage the daemon. \
             Give admin_key another value."
        );
    } else if keys.has_admin_key() {
        info!("admin_key is set: api_key runs models, only admin_key manages the daemon");
    }
    let auth_policy =
        std::sync::Arc::new(crate::server::auth::AuthPolicy::from_config(keys, config));
    if config.unsafe_disable_auth {
        warn!(
            "unsafe_disable_auth is true — every request is allowed unauthenticated. \
             Do NOT use this in production."
        );
        println!(
            "⚠ unsafe_disable_auth=true — daemon is fully open. Disable in config.toml for any non-dev use."
        );
    } else if let Some(open_bind) = network_bind(&bind_addr, config)
        && !has_any_key
        && config.trusted_networks.is_empty()
    {
        // No coverage at all: bind public, no token, no allowlist. By default
        // we just warn (every request will 401, daemon stays up). Opt-in
        // strict mode via env refuses startup so misconfigured prod boxes
        // fail loudly instead of silently rejecting traffic.
        let refuse = std::env::var("LMFORGE_REFUSE_UNSAFE_BIND")
            .ok()
            .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let msg = format!(
            "Bind {open_bind} has no api_key and no trusted_networks — external requests will 401. \
             Add a CIDR to trusted_networks (e.g. 192.168.0.0/16) or set api_key in config.toml."
        );
        if refuse {
            anyhow::bail!("{msg} Refusing to start because LMFORGE_REFUSE_UNSAFE_BIND is set.");
        }
        warn!(bind = %open_bind, "{msg}");
        println!("⚠ {msg}");
    }

    // Pre-warm the requested model if provided
    if let Some(m) = model {
        println!("⚙ Pre-warming model: {}", m);
        let app_state_clone = app_state.clone();
        tokio::spawn(async move {
            let _ = app_state_clone.ensure_model(&m, None).await;
        });
    }

    // Auto-load: serial cold-load of configured models so the first request to
    // each is warm. We run this in the background so the API is reachable while
    // models load — clients hitting an unloaded model just pay the usual
    // ensure_model cost on first use.
    if !config.orchestrator.auto_load.is_empty() {
        let auto_load = config.orchestrator.auto_load.clone();
        let app_state_clone = app_state.clone();
        tokio::spawn(async move {
            let total = auto_load.len();
            for (i, model_id) in auto_load.iter().enumerate() {
                let n = i + 1;
                info!(model = %model_id, "auto_load {}/{}: starting cold-load", n, total);
                println!("⚙ auto_load {}/{}: {}", n, total, model_id);
                match app_state_clone.ensure_model(model_id, None).await {
                    Ok(port) => {
                        info!(model = %model_id, port, "auto_load {}/{}: ready", n, total);
                        println!("  ✓ {} ready on port {}", model_id, port);
                    }
                    Err(_) => {
                        warn!(model = %model_id, "auto_load {}/{}: failed", n, total);
                        println!(
                            "  ✗ {} failed (see logs); continuing with next model",
                            model_id
                        );
                    }
                }
            }
            info!("auto_load: all {} models processed", total);
        });
    }

    // Background re-pull migration (deferred from the startup drain). Runs the
    // queued re-downloads sequentially through the shared `pull_core`, holding
    // `pull_in_flight` for the whole queue so user pulls + storage changes are
    // blocked, and surfaces progress via `migration_status` + `active_pull`.
    if let Some(manifest) = pending_repull {
        let bg_state = app_state.clone();
        tokio::spawn(async move {
            run_background_migration(bg_state, manifest).await;
        });
    }

    let concurrency = crate::server::concurrency::ConcurrencyLimit::new(
        config.resources.max_concurrent_requests as usize,
        config.resources.request_queue_size as usize,
    );
    let max_body_bytes =
        crate::server::resolve_max_body_bytes(config.resources.max_request_body_mb);
    let app = crate::server::build_router(app_state, auth_policy, concurrency, max_body_bytes);
    // Before anything listens: a certificate that does not work stops the start.
    let tls = if config.tls.enabled {
        let certificate = tls::Certificate::ensure(config)?;
        let address = format!("{}:{}", config.tls.bind_address, config.tls.port);
        let listener = tls::TlsListener::bind(&address, &certificate).await?;
        let fingerprint = certificate.fingerprint()?;
        info!(addr = %address, %fingerprint, "API server listening with https");
        println!("✓ https on {address}, for other machines (`lmforge tls` shows how to connect)");
        Some(listener)
    } else {
        None
    };
    let addr = format!("{}:{}", bind_addr, api_port);
    // Port was verified free in startup_cleanup — bind must succeed now.
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to bind API port {}: {}", api_port, e))?;

    info!(addr = %addr, "API server listening");

    // ConnectInfo<SocketAddr> is required by the auth middleware to extract the
    // client IP for trusted_networks matching.
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let https_app = app.clone();
    let https = async {
        let Some(listener) = tls else { return Ok(()) };
        let stop = async {
            let _ = stopped.await;
        };
        tls::serve(listener, https_app, stop).await
    };
    let http = async {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            shutdown_signal().await;
            println!("\n⚙ Shutting down...");
            let _ = stop.send(());
        })
        .await
    };
    tokio::try_join!(http, https)?;

    // Stop engines through the manager (graceful per-adapter stop), bounded.
    // Aborting the supervisor alone only drops the engine handles.
    drain_engines(&shutdown_tx, &shutdown_state).await;
    supervise_handle.abort();
    engine::daemon::remove_pid_file(&data_dir);
    println!("✓ LMForge stopped.");

    Ok(())
}

/// Ctrl-C, or SIGTERM on Unix — what systemd / launchd send on `service stop`
/// and what `lmforge stop` falls back to. The daemon used to handle only
/// Ctrl-C, so a SIGTERM killed it on the spot and every engine was reparented
/// to init, holding VRAM / RAM until the next start (seen in 2026-10-06 QA).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                warn!(error = %e, "SIGTERM handler unavailable; only Ctrl-C triggers a clean shutdown");
                tokio::signal::ctrl_c().await.ok();
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.ok();
    }
}

/// Stop every engine before the daemon exits.
async fn drain_engines(
    cmd_tx: &tokio::sync::mpsc::Sender<crate::engine::manager::ManagerCommand>,
    state: &std::sync::Arc<tokio::sync::RwLock<crate::engine::manager::EngineState>>,
) {
    if state.read().await.running_models.is_empty() {
        return;
    }
    if crate::engine::manager::unload(cmd_tx, None).await {
        info!("All engines stopped");
        return;
    }
    warn!("Engines still running after 15 s; exiting (handles are dropped and killed)");
}

/// Execute a synchronous pending migration drain after dirs are ready.
/// - Scan: rebuilds the model index from the new models_dir (prune=true).
/// - None: no-op (adopt-in-place or delete-only — dirs are already right).
///
/// `Repull` is NOT handled here — it is deferred to `run_background_migration`
/// so large re-downloads don't block daemon startup.
async fn execute_migration_drain(
    manifest: &crate::model::migration::PendingMigration,
    config: &LmForgeConfig,
) {
    use crate::model::migration::MigrationIntent;

    match manifest.intent {
        MigrationIntent::None | MigrationIntent::Scan => {
            info!("Migration drain: scanning new models_dir for models...");
            if let Err(e) = crate::cli::models::scan(
                &config.data_dir(),
                &config.models_dir(),
                Some(&config.catalogs_dir()),
                true,
            ) {
                warn!(error = %e, "Migration drain: index scan failed");
            }
        }
        // Deferred to the background task; nothing to do synchronously.
        MigrationIntent::Repull => {}
    }
}

/// Background re-pull migration runner.
///
/// Runs after the API server binds (so `/health` succeeds immediately). Holds
/// `pull_in_flight` for the entire queue — this blocks user pulls (409) and
/// `POST /lf/storage/apply`, matching the existing single-flight semantics — and
/// drives each queued model through the shared `pull_core` (identical indexing +
/// `active_pull` progress as a manual pull). Progress is surfaced via
/// `migration_status` for the global UI banner.
///
/// Persistence: after each model the manifest is rewritten (successful entry
/// removed from `repull_queue`, failed entry moved to `failed`). The manifest is
/// cleared only when both lists are empty, so an interrupted migration resumes
/// the remaining queue on the next start and failures survive for manual retry.
pub(crate) async fn run_background_migration(
    state: crate::server::AppState,
    mut manifest: crate::model::migration::PendingMigration,
) {
    use crate::model::migration::PendingMigration;
    use crate::server::MigrationStatus;
    use std::sync::atomic::Ordering;

    // Acquire the single-flight lock for the whole migration. If a manual pull
    // raced in first, wait for it; bail if cancelled while waiting.
    while state
        .pull_in_flight
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        if state.migration_cancel.load(Ordering::Acquire) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    state.migration_cancel.store(false, Ordering::Release);

    let queue = manifest.repull_queue.clone();
    let total = queue.len() + manifest.failed.len();
    let mut status = MigrationStatus {
        total,
        completed: 0,
        failed: manifest.failed.iter().map(|e| e.id.clone()).collect(),
        current: None,
        done: false,
    };
    *state.migration_status.write().await = Some(status.clone());

    info!(total, "Background re-pull migration started");

    for entry in queue {
        if state.migration_cancel.load(Ordering::Acquire) {
            info!("Background re-pull migration cancelled");
            state.pull_in_flight.store(false, Ordering::Release);
            return;
        }

        status.current = Some(entry.id.clone());
        *state.migration_status.write().await = Some(status.clone());

        match crate::server::native::pull_core(&state, &entry.id, None).await {
            Ok(()) => {
                info!(model = %entry.id, "Background re-pull: complete");
                status.completed += 1;
                manifest.repull_queue.retain(|e| e.id != entry.id);
            }
            Err(e) => {
                warn!(model = %entry.id, error = %e, "Background re-pull: failed");
                status.failed.push(entry.id.clone());
                manifest.repull_queue.retain(|e| e.id != entry.id);
                manifest.failed.push(entry.clone());
            }
        }

        status.current = None;
        *state.migration_status.write().await = Some(status.clone());

        // Persist progress after each model so a crash/restart resumes cleanly.
        if manifest.repull_queue.is_empty() && manifest.failed.is_empty() {
            let _ = PendingMigration::clear();
        } else if let Err(e) = manifest.save() {
            warn!(error = %e, "Background re-pull: failed to persist migration progress");
        }
    }

    status.current = None;
    status.done = true;
    *state.migration_status.write().await = Some(status.clone());
    state.pull_in_flight.store(false, Ordering::Release);

    info!(
        completed = status.completed,
        failed = status.failed.len(),
        "Background re-pull migration finished"
    );
}

/// Proactive startup cleanup — runs BEFORE any expensive operations.
///
/// Sequence:
///   1. Stop our daemon recorded in lmforge.pid (SIGTERM → 3s → SIGKILL)
///   2. Kill our engines recorded in engines/<id>.pid (SIGKILL immediately)
///   3. For any port still occupied after PID-based kills, use `lsof` to find
///      and kill the holding process as a last resort.
///   4. Wait until both the API port and engine port are confirmed free (up to 10s).
///      Returns Err if either port is still occupied after all attempts.
async fn startup_cleanup(
    data_dir: &std::path::Path,
    models_dir: &std::path::Path,
    api_port: u16,
    engine_port: u16,
) -> anyhow::Result<()> {
    // Only this instance's processes may be killed: engines carry the data or
    // models dir in their argv; a hung daemon is an lmforge binary. Anything
    // else (a reused PID, another instance, an unrelated app) is left alone.
    let roots = crate::util::port_owner::owned_roots(&[data_dir, models_dir]);
    stop_recorded_daemon(&engine::daemon::pid_file_path(data_dir), &roots).await;
    kill_recorded_engines(data_dir, &roots);

    // Give the OS a moment to release file descriptors
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // Verify both ports are free, killing an owned listener as a last resort;
    // a port held by anyone else is an error.
    ensure_port_free(api_port, &roots, &["lmforge"], "--port").await?;
    ensure_port_free(engine_port, &roots, &[], "LMFORGE_ENGINE_PORT").await?;

    Ok(())
}

/// Stop the previous daemon recorded in `lmforge.pid`, if it is still running
/// and really is one: SIGTERM, up to 3s to exit, then SIGKILL.
async fn stop_recorded_daemon(pid_file: &std::path::Path, roots: &[std::path::PathBuf]) {
    if let Some(pid) = crate::util::pid_file::owned_process(pid_file, roots, &["lmforge"]) {
        #[cfg(unix)]
        {
            use nix::sys::signal::{Signal, kill};
            use nix::unistd::Pid;
            let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
            warn!(
                pid,
                "Sent SIGTERM to stale LMForge daemon, waiting for clean exit"
            );
            for _ in 0..6 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if !engine::daemon::is_process_running(pid) {
                    break;
                }
            }
        }
        // Windows has no SIGTERM-like mode for windowless services.
        if engine::daemon::is_process_running(pid) {
            crate::util::port_owner::kill_pid(pid);
            warn!(pid, "Killed stale LMForge daemon");
        }
    }
    let _ = std::fs::remove_file(pid_file);
}

/// Kill the engines recorded in `<data_dir>/engines/*.pid` that are still
/// running and belong to this instance; remove every PID file.
fn kill_recorded_engines(data_dir: &std::path::Path, roots: &[std::path::PathBuf]) {
    use crate::util::port_owner::{ENGINE_EXES, kill_pid};
    let Ok(entries) = std::fs::read_dir(data_dir.join("engines")) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "pid") {
            if let Some(pid) = crate::util::pid_file::owned_process(&path, roots, ENGINE_EXES) {
                kill_pid(pid);
                warn!(pid, path = %path.display(), "Killed stale engine process");
            }
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Ensure a TCP port is free. If it is still bound after the PID-file kills,
/// kill the listeners this instance owns (see `util::port_owner`), then wait
/// up to 10s. A port held by someone else is an error, never a kill.
async fn ensure_port_free(
    port: u16,
    owned_roots: &[std::path::PathBuf],
    owned_exes: &[&str],
    override_hint: &str,
) -> anyhow::Result<()> {
    if is_port_free(port).await {
        return Ok(());
    }

    warn!(
        port,
        "Port still occupied after PID cleanup — checking who listens on it"
    );
    let foreign = crate::util::port_owner::kill_owned_listeners(port, owned_roots, owned_exes);
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    for _ in 0..9 {
        if is_port_free(port).await {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }

    let holders = if foreign.is_empty() {
        "an unidentified process".to_string()
    } else {
        foreign
            .iter()
            .map(|(pid, cmd)| format!("pid {pid} ({cmd})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    anyhow::bail!(
        "Port {port} is held by {holders}, which this LMForge instance does not own, so it \
         was left running. Stop it, or pick another port with {override_hint}."
    )
}

/// Internal engine base port: `LMFORGE_ENGINE_PORT`, else the API port + 1
/// (11430 → 11431 by default). Deriving it from the API port is what lets two
/// instances on different `--port`s coexist; a fixed 11431 made the second
/// one reclaim — i.e. kill — the first one's engine.
fn resolve_engine_port(api_port: u16) -> anyhow::Result<u16> {
    engine_port_from(
        api_port,
        std::env::var("LMFORGE_ENGINE_PORT").ok().as_deref(),
    )
}

fn engine_port_from(api_port: u16, env: Option<&str>) -> anyhow::Result<u16> {
    match env.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => {
            let p: u16 = v
                .parse()
                .map_err(|_| anyhow::anyhow!("LMFORGE_ENGINE_PORT={v} is not a port number"))?;
            anyhow::ensure!(
                p != 0 && p != api_port,
                "LMFORGE_ENGINE_PORT must be non-zero and differ from the API port ({api_port})"
            );
            Ok(p)
        }
        None => api_port.checked_add(1).ok_or_else(|| {
            anyhow::anyhow!("API port {api_port} leaves no room for the engine port")
        }),
    }
}

/// Check if a LMForge daemon is already listening and healthy on this port.
/// Performs a raw TCP GET /health with short timeouts — no extra HTTP deps.
/// Returns true only if the /health endpoint responds with a 2xx status.
async fn is_daemon_running(port: u16) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let connect = tokio::time::timeout(
        std::time::Duration::from_millis(400),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await;

    let mut stream: tokio::net::TcpStream = match connect {
        Ok(Ok(s)) => s,
        _ => return false,
    };

    let req = format!("GET /health HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    if stream.write_all(req.as_bytes()).await.is_err() {
        return false;
    }

    let mut buf = [0u8; 32];
    let read =
        tokio::time::timeout(std::time::Duration::from_millis(400), stream.read(&mut buf)).await;

    let n = match read {
        Ok(Ok(n)) if n > 0 => n,
        _ => return false,
    };

    let resp = std::str::from_utf8(&buf[..n]).unwrap_or("");
    resp.starts_with("HTTP/1") && resp.contains(" 2")
}

/// Build argv for a foreground child, preserving global flags (`--data-dir`, etc.).
fn foreground_child_argv() -> Vec<String> {
    let args: Vec<String> = std::env::args().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "start" {
            out.push(args[i].clone());
            if !args[i + 1..].iter().any(|a| a == "--foreground") {
                out.push("--foreground".to_string());
            }
            i += 1;
            while i < args.len() {
                out.push(args[i].clone());
                i += 1;
            }
            break;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

/// Default daemon mode: start the service if there is one, or else a detached
/// `start --foreground` child; wait for /health, exit.
async fn spawn_detached_daemon(
    config: &LmForgeConfig,
    api_port: u16,
    bind_addr: &str,
) -> Result<()> {
    if is_daemon_running(api_port).await {
        println!(
            "✓ LMForge already running at http://{}:{}",
            bind_addr, api_port
        );
        println!("  Use `lmforge status` to see running models.");
        return Ok(());
    }

    let argv = foreground_child_argv();
    let exe = argv
        .first()
        .cloned()
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .context("Could not resolve lmforge executable path")?;

    let mut cmd = std::process::Command::new(&exe);
    if argv.len() > 1 {
        cmd.args(&argv[1..]);
    } else {
        cmd.args(["start", "--foreground"]);
    }
    println!("Starting LMForge daemon...");
    // Next to an installed service, a child of ours would run without its
    // supervision, and keep `lmforge service restart` from having any effect.
    #[cfg(unix)]
    let by_service = std::env::args().skip(1).eq(["start"])
        && crate::cli::service::service_runs(config)
        && crate::cli::service::service_start(config).is_ok();
    #[cfg(not(unix))]
    let by_service = {
        let _ = config; // the Run key only starts it at logon
        false
    };
    if !by_service {
        let child = crate::util::subprocess::spawn_detached(&mut cmd)
            .context("Failed to spawn detached LMForge daemon")?;
        info!(pid = child.id(), "Detached daemon child spawned");
    }
    let max_attempts = 120; // 60s
    for i in 0..max_attempts {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if is_daemon_running(api_port).await {
            println!("\n✓ LMForge started at http://{}:{}", bind_addr, api_port);
            println!("  Health: http://{}:{}/health", bind_addr, api_port);
            return Ok(());
        }
        if i % 4 == 3 {
            print!(".");
            use std::io::Write;
            std::io::stdout().flush().ok();
        }
    }

    anyhow::bail!(
        "Daemon did not become healthy within 60s. Check {}logs/daemon.out.log or run `lmforge start --foreground` to see errors.",
        std::env::var("USERPROFILE")
            .map(|h| format!("{h}/.lmforge/"))
            .unwrap_or_else(|_| "~/.lmforge/".to_string())
    )
}

async fn is_port_free(port: u16) -> bool {
    tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .is_ok()
}

/// The listener other machines can reach, if there is one.
fn network_bind<'a>(bind: &'a str, config: &'a LmForgeConfig) -> Option<&'a str> {
    let https = config
        .tls
        .enabled
        .then_some(config.tls.bind_address.as_str());
    [Some(bind), https]
        .into_iter()
        .flatten()
        .find(|bind| !is_loopback_bind(bind))
}

/// True when the bind address is a loopback address.
fn is_loopback_bind(bind: &str) -> bool {
    matches!(bind, "127.0.0.1" | "localhost" | "::1")
        || bind
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// Block forced selection of an `experimental` tier engine behind a prompt
/// or env flag. Phase 5.1.
///
/// Decision matrix:
///   * Engine is NOT experimental → no-op, returns Ok.
///   * `--yes-experimental` was passed → warn-only, returns Ok.
///   * `LMFORGE_YES_EXPERIMENTAL=1` is set → warn-only, returns Ok.
///   * Non-interactive (no TTY) → bails. We never want a systemd unit to
///     silently fall through to an unsupported engine.
///   * Interactive TTY → reads y/N from stdin.
fn confirm_experimental_engine(cfg: &engine::EngineConfig, yes_flag: bool) -> anyhow::Result<()> {
    use crate::engine::registry::EngineTier;

    if cfg.tier != EngineTier::Experimental {
        return Ok(());
    }

    let banner = format!(
        "⚠ Engine `{}` is in the EXPERIMENTAL tier.\n  \
         These engines are known to break on at least one supported \
         hardware/OS combo. See `data/engines.toml` for the platform window \
         and `docs/architecture/ADR-001-engine-tiers.md` for the policy.",
        cfg.id
    );

    if yes_flag
        || std::env::var("LMFORGE_YES_EXPERIMENTAL")
            .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "yes"))
    {
        warn!(engine_id = %cfg.id, "Experimental engine forced via flag/env");
        eprintln!("{banner}");
        return Ok(());
    }

    if !is_stdin_tty() {
        anyhow::bail!(
            "{banner}\n  \
             Refusing to start in non-interactive mode without explicit \
             opt-in. Pass --yes-experimental or set LMFORGE_YES_EXPERIMENTAL=1."
        );
    }

    eprintln!("{banner}");
    eprint!("  Continue with `{}`? [y/N]: ", cfg.id);
    use std::io::Write;
    std::io::stderr().flush().ok();

    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim().eq_ignore_ascii_case("y") {
        Ok(())
    } else {
        anyhow::bail!(
            "Aborted by user — experimental engine `{}` not started.",
            cfg.id
        );
    }
}

#[cfg(unix)]
fn is_stdin_tty() -> bool {
    // SAFETY: isatty is a simple syscall on a stable fd number.
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
}

#[cfg(windows)]
fn is_stdin_tty() -> bool {
    // The Windows equivalent (GetFileType + FILE_TYPE_CHAR) requires the
    // winapi crate. For the CLI we just refuse non-interactive opt-in on
    // Windows; cheap and safe.
    true
}

/// True when the selected engine has a runnable install on disk.
fn engine_is_ready(
    engine: &engine::EngineConfig,
    profile: &crate::hardware::probe::HardwareProfile,
    data_dir: &std::path::Path,
    llamacpp_override: Option<&std::path::Path>,
) -> bool {
    if engine.id == "llamacpp" {
        if llamacpp_override.is_some() {
            return true;
        }
        let legacy = data_dir.join("engines").join("llama-server");
        if legacy.is_file() {
            return true;
        }
        let state = engine::installer::scan_variant_state(data_dir, profile);
        let active = engine::variant::select(profile, &state);
        return engine::installer::variant_installed(data_dir, active, profile);
    }

    let cmd = resolve_engine_cmd(engine, data_dir);
    if std::path::Path::new(&cmd).is_file() {
        return true;
    }
    command_exists(&cmd)
}

/// Resolve the engine command path
fn resolve_engine_cmd(engine: &engine::EngineConfig, data_dir: &std::path::Path) -> String {
    let cmd = &engine.start_cmd;

    // Check venv
    let venv_bin = data_dir
        .join("engines")
        .join(&engine.id)
        .join("venv")
        .join("bin")
        .join(cmd);
    if venv_bin.exists() {
        return venv_bin.to_string_lossy().to_string();
    }

    // Check local engines dir
    let local_bin = data_dir.join("engines").join(cmd);
    if local_bin.exists() {
        return local_bin.to_string_lossy().to_string();
    }

    cmd.clone()
}

/// Check if a command exists (cross-platform)
fn command_exists(cmd: &str) -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("which")
            .arg(cmd)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        crate::util::subprocess::hidden("where")
            .arg(cmd)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::registry::{EngineConfig, EngineTier};

    /// A daemon dir after a crash or power cut: every PID file names `pid`.
    fn stale_data_dir(pid: u32) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("engines")).unwrap();
        for file in ["lmforge.pid", "engines/llamacpp_11431.pid"] {
            std::fs::write(dir.path().join(file), pid.to_string()).unwrap();
        }
        dir
    }

    async fn clean_pid_files(dir: &std::path::Path) {
        let roots = [dir.to_path_buf()];
        stop_recorded_daemon(&dir.join("lmforge.pid"), &roots).await;
        kill_recorded_engines(dir, &roots);
        assert!(!dir.join("lmforge.pid").exists());
        assert!(!dir.join("engines/llamacpp_11431.pid").exists());
    }

    #[tokio::test]
    async fn startup_leaves_a_foreign_process_named_by_a_stale_pid_file_running() {
        let mut foreign = crate::util::pid_file::test_support::Helper::unrelated();
        let dir = stale_data_dir(foreign.0.id());
        clean_pid_files(dir.path()).await;
        assert!(foreign.is_running());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_kills_its_own_leftover_engine() {
        let dir = stale_data_dir(0);
        let mut engine =
            crate::util::pid_file::test_support::Helper::with_argument(&dir.path().join("models"));
        let pid_file = dir.path().join("engines/llamacpp_11431.pid");
        std::fs::write(&pid_file, engine.0.id().to_string()).unwrap();
        kill_recorded_engines(dir.path(), &[dir.path().to_path_buf()]);
        engine.0.wait().unwrap(); // returns only because the engine was killed
        assert!(!pid_file.exists());
    }

    #[test]
    fn engine_port_follows_the_api_port() {
        assert_eq!(engine_port_from(11430, None).unwrap(), 11431);
        assert_eq!(engine_port_from(11530, None).unwrap(), 11531);
        assert_eq!(engine_port_from(11530, Some("  ")).unwrap(), 11531);
        assert!(engine_port_from(u16::MAX, None).is_err());
    }

    #[test]
    fn engine_port_env_override_is_validated() {
        assert_eq!(engine_port_from(11430, Some("12000")).unwrap(), 12000);
        assert!(engine_port_from(11430, Some("11430")).is_err());
        assert!(engine_port_from(11430, Some("0")).is_err());
        assert!(engine_port_from(11430, Some("eleven")).is_err());
    }

    fn experimental_cfg() -> EngineConfig {
        EngineConfig {
            id: "sglang".to_string(),
            tier: EngineTier::Experimental,
            ..Default::default()
        }
    }

    fn default_cfg() -> EngineConfig {
        EngineConfig {
            id: "llamacpp".to_string(),
            tier: EngineTier::Default,
            ..Default::default()
        }
    }

    #[test]
    fn an_engine_named_by_the_environment_counts_as_installed() {
        let data_dir = tempfile::tempdir().unwrap();
        let profile = crate::hardware::probe::HardwareProfile::default();
        let named = std::path::Path::new("/opt/llamacpp/llama-server");
        let ready =
            |cfg: &EngineConfig, binary| engine_is_ready(cfg, &profile, data_dir.path(), binary);
        assert!(!ready(&default_cfg(), None));
        assert!(ready(&default_cfg(), Some(named)));
        // The variable names llama.cpp only.
        let other = EngineConfig {
            start_cmd: "no-such-engine".to_string(),
            ..experimental_cfg()
        };
        assert!(!ready(&other, Some(named)));
    }

    #[test]
    fn confirm_skips_for_non_experimental_engines() {
        let cfg = default_cfg();
        assert!(confirm_experimental_engine(&cfg, false).is_ok());
        assert!(confirm_experimental_engine(&cfg, true).is_ok());
    }

    #[test]
    fn confirm_allows_experimental_with_yes_flag() {
        let cfg = experimental_cfg();
        assert!(confirm_experimental_engine(&cfg, true).is_ok());
    }

    #[test]
    fn confirm_allows_experimental_with_env() {
        // The function reads LMFORGE_YES_EXPERIMENTAL — we set it, run, unset.
        // SAFETY: process-global env access is sound on single-threaded test
        // exec and our test runner doesn't fork between tests.
        unsafe { std::env::set_var("LMFORGE_YES_EXPERIMENTAL", "1") };
        let cfg = experimental_cfg();
        let result = confirm_experimental_engine(&cfg, false);
        unsafe { std::env::remove_var("LMFORGE_YES_EXPERIMENTAL") };
        assert!(result.is_ok());
    }
}
