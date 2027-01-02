use anyhow::{Context, Result};
use tracing::info;

use crate::cli::daemon_client::{DaemonClient, refusal};
use crate::config::LmForgeConfig;
use crate::model::folders;
use crate::model::index::{
    CAPS_DETECTOR_VERSION, ModelEntry, ModelIndex, detect_capabilities, dir_size,
};
use crate::model::resolver::{catalog_entry_of_folder, quantization_folder, quantization_of_file};
use crate::model::weights::GgufWeights;

use super::ModelsAction;

/// How long the daemon may take to answer.
const ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// `lmforge models list/remove/unload` — Manage installed models
pub async fn run(config: &LmForgeConfig, action: ModelsAction) -> Result<()> {
    let data_dir = config.data_dir();
    let models_dir = config.models_dir();

    match action {
        ModelsAction::List => {
            let idx = ModelIndex::load(&data_dir, &models_dir)?;
            let models = idx.list();

            if models.is_empty() {
                println!("No models installed.");
                println!("Pull a model with: lmforge pull mlx-community/Qwen3.5-4B-OptiQ-4bit");
                return Ok(());
            }

            println!(
                "{:<42} {:<8} {:<8} {:<6} {:<6} {:<7} {:<6} {:<6} {:>9}",
                "MODEL", "FORMAT", "ENGINE", "CHAT", "EMBED", "RERANK", "THINK", "DIMS", "SIZE"
            );
            println!("{}", "─".repeat(110));

            let mut total_bytes: u64 = 0;
            for m in models {
                total_bytes += m.size_bytes;
                let dims = m
                    .capabilities
                    .embedding_dims
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| "–".to_string());
                println!(
                    "{:<42} {:<8} {:<8} {:<6} {:<6} {:<7} {:<6} {:<6} {:>9}",
                    m.id,
                    m.format,
                    m.engine,
                    if m.capabilities.chat { "✓" } else { "–" },
                    if m.capabilities.embeddings {
                        "✓"
                    } else {
                        "–"
                    },
                    if m.capabilities.reranking {
                        "✓"
                    } else {
                        "–"
                    },
                    if m.capabilities.thinking {
                        "✓"
                    } else {
                        "–"
                    },
                    dims,
                    fmt_size(m.size_bytes),
                );
            }

            println!("{}", "─".repeat(110));
            println!(
                "{:<42} {:>9}  ({} model(s))",
                "Total",
                fmt_size(total_bytes),
                models.len()
            );

            for (id, defect) in crate::model::rerank_head::defective_gguf_rerankers(&idx) {
                println!();
                println!("⚠ {id}: {defect}");
                println!("  {}", crate::model::rerank_head::repull_hint(&id));
            }
        }

        ModelsAction::Remove { name } => {
            let mut idx = ModelIndex::load(&data_dir, &models_dir)?;

            if let Some(entry) = idx.remove(&name) {
                let sharing = idx.others_in_folder(&entry).join(", ");
                let model_path = std::path::Path::new(&entry.path);
                if sharing.is_empty() && model_path.exists() {
                    std::fs::remove_dir_all(model_path)?;
                    info!(path = %entry.path, "Deleted model files");
                }
                idx.save(&data_dir, &models_dir)?;
                if !sharing.is_empty() {
                    println!("✓ Model '{name}' removed from the list.");
                    println!(
                        "  Its files stay in {}: {sharing} is there too.",
                        entry.path
                    );
                    return Ok(());
                }
                println!(
                    "✓ Model '{}' removed ({}).",
                    name,
                    fmt_size(entry.size_bytes)
                );
            } else {
                println!("Model '{}' not found.", name);
                println!("List installed models with: lmforge models list");
            }
        }

        ModelsAction::Scan { prune } => {
            separate_quantizations(config).await;
            scan(&data_dir, &models_dir, Some(&config.catalogs_dir()), prune)?;
        }

        ModelsAction::Unload => {
            // The daemon answers when the engine has stopped, at most after 15 s.
            let daemon = DaemonClient::new(config, Some(std::time::Duration::from_secs(20)))?;
            match daemon.post("/lf/model/unload").send().await {
                Ok(resp) if resp.status().is_success() => {
                    println!("✓ Unloaded. Model files remain on disk.");
                    println!("  The next request for a model loads it again.");
                }
                Ok(resp) => {
                    anyhow::bail!("The daemon did not unload it: {}", refusal(resp).await);
                }
                Err(e) => {
                    anyhow::bail!("Could not reach daemon (is it running?): {}", e);
                }
            }
        }
    }

    Ok(())
}

/// Give each quantization in a mixed folder its own; see [`folders::mixed`].
/// A folder with a loaded model is left alone, and so is one that cannot be
/// handled: the scan that follows must run in any case.
async fn separate_quantizations(config: &LmForgeConfig) {
    let (data_dir, models_dir) = (config.data_dir(), config.models_dir());
    let mut idx = ModelIndex::load(&data_dir, &models_dir).unwrap_or_default();
    let separations = folders::mixed(&idx, &models_dir, Some(&config.catalogs_dir()));
    if !separations.is_empty() {
        let loaded = match loaded_models(config).await {
            Ok(loaded) => loaded,
            Err(e) => {
                println!("⚠ Quantizations that share a folder were not separated: {e:#}.");
                return;
            }
        };
        let in_use: std::collections::HashMap<String, String> = loaded
            .into_iter()
            .filter_map(|id| Some((idx.get(&id)?.path.clone(), id)))
            .collect();
        let mut left_alone = std::collections::HashSet::new();
        for separation in &separations {
            let folder = &separation.folder;
            let path = models_dir.join(folder).to_string_lossy().into_owned();
            if let Some(id) = in_use.get(&path) {
                if left_alone.insert(folder) {
                    println!(
                        "⚠ {folder} holds several quantizations, but {id} is loaded. Run \
                         `lmforge models unload`, then scan again."
                    );
                }
                continue;
            }
            match folders::separate(separation, &mut idx, &data_dir, &models_dir) {
                Ok(()) => println!("  {separation}"),
                Err(e) => println!("⚠ {folder} was not separated: {e:#}"),
            }
        }
    }
    folders::remove_emptied(&idx, &models_dir);
}

/// Models that a daemon on this machine has loaded; none without a daemon.
async fn loaded_models(config: &LmForgeConfig) -> Result<Vec<String>> {
    let daemon = DaemonClient::new(config, Some(ANSWER_TIMEOUT))?;
    let response = match daemon.get("/lf/status").send().await {
        Err(e)
            if e.is_connect() && !crate::engine::daemon::is_daemon_running(&config.data_dir()) =>
        {
            return Ok(Vec::new());
        }
        response => response
            .and_then(|r| r.error_for_status())
            .context("the daemon does not say which models it has loaded")?,
    };
    let status: serde_json::Value = response.json().await?;
    let models = status["running_models"]
        .as_array()
        .context("the daemon's status has no list of loaded models")?;
    let ids = models.iter().filter_map(|m| m["model_id"].as_str());
    Ok(ids.map(str::to_string).collect())
}

/// What to tell the user about folders that [`separate_quantizations`] would
/// change. `None` when there are none.
pub(crate) fn mixed_folders_notice(config: &LmForgeConfig) -> Option<String> {
    let models_dir = config.models_dir();
    let idx = ModelIndex::load(&config.data_dir(), &models_dir).ok()?;
    let separations = folders::mixed(&idx, &models_dir, Some(&config.catalogs_dir()));
    let shared = separations.iter().any(|s| !s.files.is_empty());
    let mut names: Vec<&str> = separations.iter().map(|s| s.folder.as_str()).collect();
    names.dedup();
    let names = names.join(", ");
    match (names.is_empty(), shared) {
        (true, _) => None,
        (_, true) => Some(format!(
            "Several quantizations share a folder, and only the largest of them runs: {names}. \
             Run `lmforge models scan` to give each its own."
        )),
        (_, false) => Some(format!(
            "Models have moved out of a folder that they shared: {names}. \
             Run `lmforge models scan` to find them."
        )),
    }
}

/// Rebuild the model index from the model directories on disk.
///
/// For each subdirectory under `models_dir` we (re-)detect capabilities and
/// recompute size. Existing entries keep their `hf_repo`, `format`/`engine`,
/// and `added_at`; brand-new directories get a best-effort format inferred from
/// their files, and the name of the catalog shortcut they were pulled with when
/// it can be told; otherwise they are named after the folder. With `prune`,
/// index entries whose directory is gone are dropped.
pub(crate) fn scan(
    data_dir: &std::path::Path,
    models_dir: &std::path::Path,
    catalogs_dir: Option<&std::path::Path>,
    prune: bool,
) -> Result<()> {
    let mut idx = ModelIndex::load(data_dir, models_dir).unwrap_or_default();

    // Index existing entries by the on-disk directory name for quick lookup.
    let existing: std::collections::HashMap<String, ModelEntry> = idx
        .list()
        .iter()
        .filter_map(|e| {
            std::path::Path::new(&e.path)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| (n.to_string(), e.clone()))
        })
        .collect();

    if !models_dir.exists() {
        println!("Models directory does not exist: {}", models_dir.display());
        return Ok(());
    }

    let mut added = 0usize;
    let mut refreshed = 0usize;
    let mut found_dirs: std::collections::HashSet<String> = std::collections::HashSet::new();

    for dir_entry in std::fs::read_dir(models_dir)?.flatten() {
        let path = dir_entry.path();
        if !path.is_dir() {
            continue;
        }
        let dir_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        found_dirs.insert(dir_name.clone());

        let mut prior = existing.get(&dir_name);
        if prior.is_none()
            && let Some(reason) = crate::model::unfinished::reason(&path)
        {
            println!("  ! {dir_name} left out: {reason}. Pull the model again to finish it.");
            continue;
        }
        if prior.is_none() && !holds_weights(&path) {
            continue; // `lost+found`, an emptied folder, something of another program
        }
        let weights = GgufWeights::find(&path);
        let file = weights
            .as_ref()
            .and_then(|w| w.entry_file().file_name()?.to_str());
        // New, or named by an earlier scan after its folder, or after the one
        // that it was separated from.
        let unnamed = prior.is_none_or(|e| {
            let separated_from = |folder: &str| {
                file.and_then(quantization_of_file)
                    .is_some_and(|q| quantization_folder(folder, &q) == dir_name)
            };
            e.hf_repo.is_none() && (e.id == dir_name || separated_from(&e.id))
        });
        let shortcut = unnamed
            .then(|| catalog_entry_of_folder(&dir_name, file, catalogs_dir))
            .flatten()
            .filter(|entry| idx.list().iter().all(|m| m.id != entry.shortcut));
        if shortcut.is_some()
            && let Some(prior) = prior.take()
        {
            idx.remove(&prior.id);
        }
        let hf_repo = match &shortcut {
            Some(entry) => Some(entry.hf_repo.clone()),
            None => prior.and_then(|e| e.hf_repo.clone()),
        };
        let id = match (&shortcut, prior) {
            (Some(entry), _) => entry.shortcut.clone(),
            (None, Some(prior)) => prior.id.clone(),
            (None, None) => dir_name.clone(),
        };
        let mut caps = detect_capabilities(&path, Some(&id), hf_repo.as_deref());
        // `detect_capabilities` does not resolve MTP (probed separately at pull
        // time via gguf_inspect). Carry forward any previously-resolved value so
        // a rescan never silently drops speculative-decoding support; when there
        // is none (e.g. the entry was written by a path that skipped the probe),
        // probe the GGUF tensor names directly.
        if caps.mtp.is_none() {
            caps.mtp = prior.and_then(|e| e.capabilities.mtp);
        }
        if caps.mtp.is_none() {
            caps.mtp = crate::model::gguf_inspect::resolve_mtp_for_model(&path, None);
        }
        let format = prior
            .map(|e| e.format.clone())
            .or_else(|| shortcut.as_ref().map(|entry| entry.format.clone()))
            .unwrap_or_else(|| infer_format(&path));
        let engine = prior
            .map(|e| e.engine.clone())
            .unwrap_or_else(|| format.clone());
        let added_at = prior
            .map(|e| e.added_at.clone())
            .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());

        if prior.is_some() {
            refreshed += 1;
        } else {
            added += 1;
            println!("  + {} ({})", id, format);
        }

        idx.add(ModelEntry {
            id,
            path: path.to_string_lossy().to_string(),
            format,
            engine,
            hf_repo,
            size_bytes: dir_size(&path),
            capabilities: caps,
            added_at,
        });
    }

    let mut pruned = 0usize;
    if prune {
        let stale: Vec<String> = idx
            .list()
            .iter()
            .filter(|e| {
                std::path::Path::new(&e.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| !found_dirs.contains(n))
                    .unwrap_or(true)
            })
            .map(|e| e.id.clone())
            .collect();
        for id in stale {
            idx.remove(&id);
            pruned += 1;
            println!("  - {} (directory missing)", id);
        }
    }

    // A full rescan re-detected every model with the current detector, so the
    // persisted capabilities are now current.
    idx.caps_detector_version = CAPS_DETECTOR_VERSION;
    idx.save(data_dir, models_dir)?;
    println!(
        "\n✓ Index scan complete: {} added, {} refreshed{}, {} total.",
        added,
        refreshed,
        if prune {
            format!(", {} pruned", pruned)
        } else {
            String::new()
        },
        idx.list().len()
    );
    Ok(())
}

/// Self-healing capability re-detection, run once on daemon start.
///
/// Capabilities are persisted in `models.json` and served verbatim, so a
/// detector fix in a new build does not reach models pulled by an older build.
/// When the index's `caps_detector_version` is behind the current
/// [`CAPS_DETECTOR_VERSION`], re-detect every model's capabilities **in place**
/// (weights untouched — this only rewrites the index) and stamp the version so
/// the work runs at most once per detector bump.
///
/// Unlike [`scan`], this never adds/prunes directories and never rewrites
/// `id`/`format`/`engine`/`hf_repo`/`added_at`/`size_bytes` — it only refreshes
/// `capabilities`, and preserves the externally-resolved `mtp` flag. Missing
/// directories are skipped (left as-is), not pruned.
///
/// Returns `Ok(true)` if a heal ran, `Ok(false)` if the index was already current
/// (or empty). Failures are non-fatal to startup — the caller logs and continues.
pub(crate) fn heal_capabilities_if_stale(
    data_dir: &std::path::Path,
    models_dir: &std::path::Path,
) -> Result<bool> {
    let mut idx = ModelIndex::load(data_dir, models_dir)?;
    if idx.caps_detector_version >= CAPS_DETECTOR_VERSION {
        return Ok(false);
    }
    let from = idx.caps_detector_version;

    if idx.list().is_empty() {
        // Nothing to re-detect; just stamp so we don't re-check every boot.
        idx.caps_detector_version = CAPS_DETECTOR_VERSION;
        idx.save(data_dir, models_dir)?;
        return Ok(false);
    }

    let mut updated = 0usize;
    for entry in idx.models.iter_mut() {
        let path = std::path::Path::new(&entry.path);
        if !path.is_dir() {
            // Weights missing (unmounted volume, mid-migration) — leave the
            // entry untouched rather than clobbering it with empty caps.
            continue;
        }
        // Primary hint is the catalog shortcut `id` (e.g. `phi4:4b:reasoning:4bit`)
        // — the same signal the pull path uses, and it carries markers like
        // `:reasoning` / `:thinking` that a bare directory name may drop.
        let mut caps = detect_capabilities(path, Some(&entry.id), entry.hf_repo.as_deref());
        // Preserve the separately-probed MTP flag; probe the GGUF directly when
        // absent (entries written by the daemon pull path before it resolved
        // MTP have mtp=None, which silently disables speculative decoding).
        if caps.mtp.is_none() {
            caps.mtp = entry.capabilities.mtp;
        }
        if caps.mtp.is_none() {
            caps.mtp = crate::model::gguf_inspect::resolve_mtp_for_model(path, None);
        }
        if !capabilities_eq(&entry.capabilities, &caps) {
            updated += 1;
        }
        entry.capabilities = caps;
    }

    idx.caps_detector_version = CAPS_DETECTOR_VERSION;
    idx.save(data_dir, models_dir)?;
    info!(
        from,
        to = CAPS_DETECTOR_VERSION,
        updated,
        total = idx.list().len(),
        "Capability detector changed — re-detected model capabilities in place"
    );
    Ok(true)
}

/// Structural equality of two capability records, used only to count how many
/// entries a heal actually changed (for logging).
fn capabilities_eq(
    a: &crate::model::index::ModelCapabilities,
    b: &crate::model::index::ModelCapabilities,
) -> bool {
    a.chat == b.chat
        && a.embeddings == b.embeddings
        && a.reranking == b.reranking
        && a.thinking == b.thinking
        && a.native_reasoning == b.native_reasoning
        && a.vision == b.vision
        && a.mmproj_path == b.mmproj_path
        && a.embedding_dims == b.embedding_dims
        && a.pooling == b.pooling
        && a.mtp == b.mtp
        && a.stop_tokens == b.stop_tokens
}

/// Whether a folder holds model weights in a format that some engine loads.
fn holds_weights(dir: &std::path::Path) -> bool {
    GgufWeights::find(dir).is_some()
        || std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.ends_with(".safetensors") || name.ends_with(".bin") || name.ends_with(".npz")
            })
        })
}

/// An empty index beside a filled models folder: LMForge was installed again,
/// or the folder is shared with another machine. Without this, every request
/// fails until someone runs `lmforge models scan`.
pub(crate) fn scan_if_index_is_empty(config: &LmForgeConfig) -> Result<usize> {
    let (data_dir, models_dir) = (config.data_dir(), config.models_dir());
    if !ModelIndex::load(&data_dir, &models_dir)?.list().is_empty() {
        return Ok(0);
    }
    let folders = std::fs::read_dir(&models_dir)?.flatten();
    if !folders
        .map(|entry| entry.path())
        .any(|dir| holds_weights(&dir))
    {
        return Ok(0);
    }
    scan(&data_dir, &models_dir, Some(&config.catalogs_dir()), false)?;
    Ok(ModelIndex::load(&data_dir, &models_dir)?.list().len())
}

/// Best-effort model format inference from the files in a directory. Used for
/// directories that aren't already in the index (e.g. a freshly mounted shared
/// volume). GGUF is unambiguous; everything else defaults to `safetensors`.
fn infer_format(dir: &std::path::Path) -> String {
    let format = if GgufWeights::find(dir).is_some() {
        "gguf"
    } else {
        "safetensors"
    };
    format.to_string()
}

fn fmt_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.0} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} KB", bytes / 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::index::ModelCapabilities;

    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lmforge_heal_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn stale_phi_entry(model_dir: &std::path::Path) -> ModelEntry {
        // Simulate caps written by a pre-fix build: reasoning model with the
        // thinking toggle wrongly absent, and an MTP flag that must survive.
        ModelEntry {
            id: "phi4:4b:reasoning:4bit".to_string(),
            path: model_dir.to_string_lossy().to_string(),
            format: "gguf".to_string(),
            engine: "llamacpp".to_string(),
            hf_repo: Some("unsloth/Phi-4-mini-reasoning-GGUF".to_string()),
            size_bytes: 4,
            capabilities: ModelCapabilities {
                chat: true,
                thinking: false,
                native_reasoning: false,
                mtp: Some(true),
                ..Default::default()
            },
            added_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn scan_gives_a_pulled_model_its_shortcut_back() {
        let dir = tempfile::tempdir().unwrap();
        let models_dir = dir.path().join("models");
        let catalog = crate::model::catalog::list_for_ui("gguf");
        let repo = |id: &str| {
            let entry = catalog.iter().find(|e| e.shortcut == id).unwrap();
            entry.hf_repo.clone()
        };
        let pulled = "qwen3:0.6b:4bit";
        let folder = repo(pulled).split('/').next_back().unwrap().to_lowercase();
        for (folder, file) in [
            (folder.as_str(), "Qwen3-0.6B-Q4_K_M.gguf"),
            ("my-own-model", "weights-Q4_K_M.gguf"),
        ] {
            std::fs::create_dir_all(models_dir.join(folder)).unwrap();
            std::fs::write(models_dir.join(folder).join(file), "gguf").unwrap();
        }
        let ids = || {
            let idx = ModelIndex::load(dir.path(), &models_dir).unwrap();
            let mut ids: Vec<String> = idx.list().iter().map(|m| m.id.clone()).collect();
            ids.sort();
            (ids, idx)
        };

        scan(dir.path(), &models_dir, None, false).unwrap();
        let (names, mut idx) = ids();
        assert_eq!(names, ["my-own-model", pulled]);
        assert_eq!(idx.get(pulled).unwrap().hf_repo, Some(repo(pulled)));
        assert!(idx.get(&folder).is_some(), "the folder name still works");

        // An index from an earlier version, which named it after the folder.
        let mut entry = idx.remove(pulled).unwrap();
        (entry.id, entry.hf_repo) = (folder.clone(), None);
        idx.add(entry);
        idx.save(dir.path(), &models_dir).unwrap();
        scan(dir.path(), &models_dir, None, false).unwrap();
        assert_eq!(ids().0, ["my-own-model", pulled]);
    }

    /// Two quantizations as v0.3.0 pulled them, and a port that no daemon uses.
    /// The socket holds the daemon's port, and refuses connections until it listens.
    fn mixed_folder(dir: &std::path::Path) -> (LmForgeConfig, tokio::net::TcpSocket) {
        let port = tokio::net::TcpSocket::new_v4().unwrap();
        port.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut config = LmForgeConfig::default();
        config.port = port.local_addr().unwrap().port();
        config.data_dir = Some(dir.to_string_lossy().into_owned());
        config.models_dir = Some(dir.join("models").to_string_lossy().into_owned());
        let folder = config.models_dir().join("qwen3-0.6b-gguf");
        std::fs::create_dir_all(&folder).unwrap();
        let mut idx = ModelIndex::default();
        for (id, quantization) in [("4bit", "UD-Q4_K_XL"), ("8bit", "UD-Q8_K_XL")] {
            std::fs::write(folder.join(format!("Qwen3-0.6B-{quantization}.gguf")), id).unwrap();
            let mut entry = stale_phi_entry(&folder);
            entry.id = format!("qwen3:0.6b:{id}");
            entry.hf_repo = Some("unsloth/Qwen3-0.6B-GGUF".to_string());
            idx.add(entry);
        }
        idx.save(dir, &config.models_dir()).unwrap();
        (config, port)
    }

    #[tokio::test]
    async fn an_empty_index_is_filled_at_start_and_other_folders_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _port) = mixed_folder(dir.path());
        let index = |config: &LmForgeConfig| {
            ModelIndex::load(&config.data_dir(), &config.models_dir()).unwrap()
        };
        let installed = index(&config).list().len();
        assert_eq!(scan_if_index_is_empty(&config).unwrap(), 0, "not empty");
        assert_eq!(index(&config).list().len(), installed);

        ModelIndex::default()
            .save(&config.data_dir(), &config.models_dir())
            .unwrap();
        std::fs::create_dir(config.models_dir().join("lost+found")).unwrap();
        assert!(scan_if_index_is_empty(&config).unwrap() > 0);
        let ids: Vec<String> = index(&config).list().iter().map(|m| m.id.clone()).collect();
        assert!(!ids.contains(&"lost+found".to_string()), "{ids:?}");
    }

    fn folders_of_models(config: &LmForgeConfig) -> Vec<(String, String)> {
        let idx = ModelIndex::load(&config.data_dir(), &config.models_dir()).unwrap();
        let folder = |m: &ModelEntry| {
            let path = std::path::Path::new(&m.path);
            path.file_name().unwrap().to_string_lossy().into_owned()
        };
        let models = idx.list().iter();
        let mut all: Vec<_> = models.map(|m| (m.id.clone(), folder(m))).collect();
        all.sort();
        all
    }

    #[tokio::test]
    async fn scan_separates_quantizations_that_share_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _no_daemon) = mixed_folder(dir.path());
        let notice = mixed_folders_notice(&config).unwrap();
        assert!(notice.contains("qwen3-0.6b-gguf"), "{notice}");
        let apart = [
            ("qwen3:0.6b:4bit", "qwen3-0.6b-gguf-ud-q4_k_xl"),
            ("qwen3:0.6b:8bit", "qwen3-0.6b-gguf-ud-q8_k_xl"),
        ]
        .map(|(id, folder)| (id.to_string(), folder.to_string()));
        for _ in 0..2 {
            let scan = ModelsAction::Scan { prune: false };
            run(&config, scan).await.unwrap();
            assert_eq!(folders_of_models(&config), apart);
            assert!(mixed_folders_notice(&config).is_none());
        }

        // The names come back from the new folders too.
        std::fs::remove_file(dir.path().join("models.json")).unwrap();
        let scan = ModelsAction::Scan { prune: false };
        run(&config, scan).await.unwrap();
        assert_eq!(folders_of_models(&config), apart);
    }

    #[test]
    fn scan_leaves_out_a_model_whose_download_did_not_end() {
        let dir = tmp_dir("scan_unfinished");
        let models = dir.join("models");
        for (folder, file) in [
            ("half", "w.gguf.part"),
            ("half", "v.gguf"),
            ("whole", "w.gguf"),
        ] {
            std::fs::create_dir_all(models.join(folder)).unwrap();
            std::fs::write(models.join(folder).join(file), b"fake-weights").unwrap();
        }
        scan(&dir, &models, None, false).unwrap();
        let ids = |dir: &std::path::Path| -> Vec<String> {
            let index = ModelIndex::load(dir, &models).unwrap();
            index.list().iter().map(|m| m.id.clone()).collect()
        };
        assert_eq!(ids(&dir), ["whole"]);

        std::fs::rename(models.join("half/w.gguf.part"), models.join("half/w.gguf")).unwrap();
        scan(&dir, &models, None, false).unwrap();
        assert_eq!(ids(&dir).len(), 2);
    }

    #[tokio::test]
    async fn another_machine_with_the_same_models_folder_finds_them_by_a_scan() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _no_daemon) = mixed_folder(dir.path());
        let mut other = config.clone();
        other.data_dir = Some(dir.path().join("other").to_string_lossy().into_owned());
        std::fs::create_dir_all(other.data_dir()).unwrap();
        let index = |config: &LmForgeConfig| config.data_dir().join("models.json");
        std::fs::copy(index(&config), index(&other)).unwrap();

        let scan = || ModelsAction::Scan { prune: true };
        run(&config, scan()).await.unwrap();
        let notice = mixed_folders_notice(&other).unwrap();
        assert!(notice.contains("have moved"), "{notice}");
        run(&other, scan()).await.unwrap();
        assert_eq!(folders_of_models(&other), folders_of_models(&config));
        assert!(mixed_folders_notice(&other).is_none());
    }

    #[tokio::test]
    async fn scan_gives_separated_models_without_a_name_their_shortcuts() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _no_daemon) = mixed_folder(dir.path());
        let mut idx = ModelIndex::load(dir.path(), &config.models_dir()).unwrap();
        idx.models.truncate(1);
        idx.models[0].id = "qwen3-0.6b-gguf".to_string();
        idx.models[0].hf_repo = None;
        idx.save(dir.path(), &config.models_dir()).unwrap();

        let scan = ModelsAction::Scan { prune: false };
        run(&config, scan).await.unwrap();
        let names: Vec<String> = folders_of_models(&config)
            .into_iter()
            .map(|m| m.0)
            .collect();
        assert_eq!(names, ["qwen3:0.6b:4bit", "qwen3:0.6b:8bit"]);
    }

    #[tokio::test]
    async fn scan_does_not_separate_what_the_daemon_has_loaded_or_may_have() {
        use axum::{Json, http::StatusCode, routing::get};
        let loaded = |id: &str| {
            let body = serde_json::json!({ "running_models": [{ "model_id": id }] });
            axum::Router::new().route("/lf/status", get(move || async { Json(body) }))
        };
        let no_answer =
            axum::Router::new().route("/lf/status", get(|| async { StatusCode::UNAUTHORIZED }));
        for (daemon, separated) in [
            (loaded("qwen3:0.6b:8bit"), false),
            (loaded("qwen3-0.6b-gguf"), false),
            (no_answer, false),
            (loaded("another"), true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (config, port) = mixed_folder(dir.path());
            let listener = port.listen(16).unwrap();
            let server = tokio::spawn(async { axum::serve(listener, daemon).await });
            let scan = ModelsAction::Scan { prune: false };
            run(&config, scan).await.unwrap();
            server.abort();
            let still_mixed = config.models_dir().join("qwen3-0.6b-gguf").exists();
            assert_eq!(still_mixed, !separated);
            assert_eq!(folders_of_models(&config).len(), 2);
        }
    }

    #[tokio::test]
    async fn removing_one_quantization_keeps_the_files_of_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = LmForgeConfig::default();
        config.data_dir = Some(dir.path().to_string_lossy().into_owned());
        config.models_dir = Some(dir.path().join("models").to_string_lossy().into_owned());
        let folder = config.models_dir().join("m-gguf");
        std::fs::create_dir_all(&folder).unwrap();
        let mut idx = ModelIndex::default();
        for id in ["m:4bit", "m:8bit"] {
            let mut entry = stale_phi_entry(&folder);
            entry.id = id.to_string();
            idx.add(entry);
        }
        idx.save(dir.path(), &config.models_dir()).unwrap();

        for (id, files_stay) in [("m:4bit", true), ("m:8bit", false)] {
            let name = id.to_string();
            run(&config, ModelsAction::Remove { name }).await.unwrap();
            assert_eq!(folder.exists(), files_stay, "after removing {id}");
        }
    }

    #[test]
    fn heal_redetects_stale_reasoning_model_and_preserves_mtp() {
        let data_dir = tmp_dir("data");
        let models_dir = tmp_dir("models");
        let model_dir = models_dir.join("phi-4-mini-reasoning-gguf");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(
            model_dir.join("Phi-4-mini-reasoning-Q4_K_M.gguf"),
            b"fake-weights",
        )
        .unwrap();

        // Persist an index stamped with an old detector version (0).
        let mut idx = ModelIndex {
            models: vec![stale_phi_entry(&model_dir)],
            ..Default::default()
        };
        idx.caps_detector_version = 0;
        idx.save(&data_dir, &models_dir).unwrap();

        let healed = heal_capabilities_if_stale(&data_dir, &models_dir).unwrap();
        assert!(healed, "stale index must be healed");

        let reloaded = ModelIndex::load(&data_dir, &models_dir).unwrap();
        let e = reloaded.get("phi4:4b:reasoning:4bit").unwrap();
        assert!(e.capabilities.thinking, "reasoning toggle must be restored");
        assert!(
            e.capabilities.native_reasoning,
            "reasoning model must be locked (native)"
        );
        assert_eq!(
            e.capabilities.mtp,
            Some(true),
            "separately-probed MTP flag must be preserved across heal"
        );
        assert_eq!(
            reloaded.caps_detector_version, CAPS_DETECTOR_VERSION,
            "detector version must be stamped current"
        );

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&models_dir);
    }

    #[test]
    fn heal_is_noop_when_already_current() {
        let data_dir = tmp_dir("data_cur");
        let models_dir = tmp_dir("models_cur");
        let model_dir = models_dir.join("phi-4-mini-reasoning-gguf");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("w.gguf"), b"fake-weights").unwrap();

        let mut idx = ModelIndex {
            models: vec![stale_phi_entry(&model_dir)],
            ..Default::default()
        };
        idx.caps_detector_version = CAPS_DETECTOR_VERSION; // already current
        idx.save(&data_dir, &models_dir).unwrap();

        let healed = heal_capabilities_if_stale(&data_dir, &models_dir).unwrap();
        assert!(!healed, "current index must not be re-detected");

        // Caps left untouched (still the stale values we wrote).
        let reloaded = ModelIndex::load(&data_dir, &models_dir).unwrap();
        let e = reloaded.get("phi4:4b:reasoning:4bit").unwrap();
        assert!(
            !e.capabilities.thinking,
            "no-op heal must not rewrite capabilities"
        );

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&models_dir);
    }

    #[test]
    fn old_index_json_without_field_reads_as_version_zero() {
        let data_dir = tmp_dir("data_old");
        let models_dir = tmp_dir("models_old");
        // Index JSON as written before caps_detector_version existed.
        let json = r#"{"schema_version":2,"models":[]}"#;
        std::fs::write(data_dir.join("models.json"), json).unwrap();

        let idx = ModelIndex::load(&data_dir, &models_dir).unwrap();
        assert_eq!(
            idx.caps_detector_version, 0,
            "missing field must default to 0 (stale)"
        );
        assert!(idx.caps_detector_version < CAPS_DETECTOR_VERSION);

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&models_dir);
    }
}
