use anyhow::{Context, Result};
use tracing::info;

use crate::config::LmForgeConfig;
use crate::hardware;

/// `lmforge init` — Probe hardware, select engine, install if needed
pub async fn run(config: &LmForgeConfig) -> Result<()> {
    info!("Running lmforge init...");

    // Ensure data directory exists
    let data_dir = config.data_dir();

    ensure_config_file(config)?;

    // Always ensure all expected subdirs exist — create_dir_all is idempotent.
    // This also re-creates any dirs that uninstall-core.sh removed (e.g. engines/).
    let models_dir = config.models_dir();
    std::fs::create_dir_all(data_dir.join("engines"))
        .with_context(|| format!("Cannot create engines dir: {}", data_dir.display()))?;
    std::fs::create_dir_all(&models_dir)
        .with_context(|| format!("Cannot create models dir: {}", models_dir.display()))?;
    std::fs::create_dir_all(data_dir.join("logs"))
        .with_context(|| format!("Cannot create logs dir: {}", data_dir.display()))?;
    info!("Ensured data directories at {}", data_dir.display());

    let catalogs_dir = config.catalogs_dir();
    if !catalogs_dir.exists() {
        std::fs::create_dir_all(&catalogs_dir)
            .with_context(|| format!("Cannot create catalogs dir: {}", catalogs_dir.display()))?;
    }

    let mlx_defaults = include_str!("../../data/catalogs/mlx.json");
    std::fs::write(catalogs_dir.join("mlx.json"), mlx_defaults)
        .with_context(|| format!("Cannot write mlx.json to {}", catalogs_dir.display()))?;

    let safetensors_defaults = include_str!("../../data/catalogs/safetensors.json");
    std::fs::write(catalogs_dir.join("safetensors.json"), safetensors_defaults).with_context(
        || {
            format!(
                "Cannot write safetensors.json to {}",
                catalogs_dir.display()
            )
        },
    )?;

    let gguf_defaults = include_str!("../../data/catalogs/gguf.json");
    std::fs::write(catalogs_dir.join("gguf.json"), gguf_defaults)
        .with_context(|| format!("Cannot write gguf.json to {}", catalogs_dir.display()))?;

    // EXL3 catalog ships intentionally empty (see file header) — TabbyAPI
    // is opt-in and EXL3 repos use per-bpw branches that the resolver
    // doesn't yet read from catalog shortcuts.
    let exl3_defaults = include_str!("../../data/catalogs/exl3.json");
    std::fs::write(catalogs_dir.join("exl3.json"), exl3_defaults)
        .with_context(|| format!("Cannot write exl3.json to {}", catalogs_dir.display()))?;

    // Hardware probe
    println!("⚙ Detecting hardware...");
    let profile = hardware::detect()?;
    println!("  {}", profile);
    println!();

    // Save hardware profile for later use
    let profile_json =
        serde_json::to_string_pretty(&profile).context("Failed to serialize hardware profile")?;
    let profile_path = data_dir.join("hardware.json");
    std::fs::write(&profile_path, &profile_json)
        .with_context(|| format!("Cannot write hardware.json to {}", profile_path.display()))?;
    info!(path = %profile_path.display(), "Hardware profile saved");

    // Print summary
    println!(
        "  OS:         {:?}{}",
        profile.os,
        if profile.is_wsl { " (WSL2)" } else { "" }
    );
    println!("  Arch:       {:?}", profile.arch);
    println!(
        "  GPU:        {:?}{}{}",
        profile.gpu_vendor,
        if profile.gpu_count > 1 {
            format!(" x{}", profile.gpu_count)
        } else {
            String::new()
        },
        match profile.compute_cap {
            Some((maj, min)) => format!(" (sm_{}{})", maj, min),
            None => String::new(),
        }
    );
    if let Some(ref runtime) = profile.cuda_runtime_version {
        let driver = profile.cuda_driver_version.as_deref().unwrap_or("unknown");
        println!("  CUDA:       runtime {} | driver {}", runtime, driver);
    }
    if profile.os == crate::hardware::probe::Os::Windows
        && profile.gpu_vendor == crate::hardware::probe::GpuVendor::Nvidia
    {
        // WDDM's default sysmem-fallback silently pages VRAM to system RAM
        // under pressure: 4-6x slower decode, and corrupted output observed
        // on Blackwell + 610.x (2026-07-06). Only settable via Control Panel.
        println!("  Hint:       set 'CUDA - Sysmem Fallback Policy' to 'Prefer No Sysmem");
        println!("              Fallback' in NVIDIA Control Panel → Manage 3D Settings.");
        println!("              (Avoids slow/unstable VRAM spills under memory pressure.)");
    }
    println!(
        "  VRAM:       {:.1} GB{}",
        profile.vram_gb,
        if profile.unified_mem {
            " (unified memory)"
        } else {
            ""
        }
    );
    println!("  RAM:        {:.1} GB", profile.total_ram_gb);
    println!(
        "  CPU:        {} ({} cores)",
        profile.cpu_model, profile.cpu_cores
    );
    let tier = crate::hardware::vram::quant_tier(profile.vram_gb, profile.total_ram_gb);
    match tier {
        Some(t) => println!("  Quant tier: {}", t),
        None => {
            println!("  Quant tier: ⚠  Below minimum");
            eprintln!();
            eprintln!("  ⚠  Warning: This system is below the minimum recommended specification");
            eprintln!("     for LLM inference (8 GB RAM or 3 GB VRAM).");
            eprintln!();
            eprintln!("     LMForge will still install the engine. You can:");
            eprintln!("     • Run a small model manually:  lmforge pull <model>");
            eprintln!("       (look for 1B or 3B models with Q4_K_S quantization)");
            eprintln!("     • Upgrade to a machine with ≥ 8 GB RAM for a better experience");
            eprintln!();
        }
    }
    println!();

    // Engine selection
    println!("⚙ Selecting engine...");
    let user_engines_path = data_dir.join("engines.toml");
    let registry = crate::engine::EngineRegistry::load(if user_engines_path.exists() {
        Some(user_engines_path.as_path())
    } else {
        None
    })
    .context("Failed to load engine registry")?;
    let selected = registry
        .select(&profile)
        .context("No compatible engine found for this hardware")?;
    println!(
        "  Selected: {} v{} ({})",
        selected.name, selected.version, selected.id
    );
    println!("  Format:   {}", selected.model_format);
    println!("  Install:  {}", selected.install_method);

    // For binary-install engines (currently just llama.cpp), preview the exact
    // build we're about to fetch. On Linux this follows the variant-aware init
    // plan (cuda12 manifest tarball when hardware allows); on Windows it still
    // uses the legacy upstream asset naming from resolve_platform.
    if selected.install_method == "binary" {
        if profile.os == crate::hardware::probe::Os::Linux {
            let plan = crate::engine::variant::init_target_variant(&profile);
            println!(
                "  Variant:  {} ({})",
                plan.variant,
                if plan.use_manifest {
                    "manifest tarball"
                } else {
                    "legacy upstream"
                }
            );
            if let Some(ref hint) = plan.hint {
                println!("            {hint}");
            }
        } else if let Ok((variant, ext)) = crate::engine::installer::resolve_platform(&profile) {
            println!("  Variant:  {}.{}", variant, ext);
        }
        if let Ok(override_val) = std::env::var("LMFORGE_LLAMACPP_VARIANT")
            && !override_val.eq_ignore_ascii_case("auto")
        {
            println!("            (forced by LMFORGE_LLAMACPP_VARIANT={override_val})");
        }
    }
    println!();

    // Engine installation
    println!("⚙ Installing engine...");
    let install_result =
        if selected.id == "llamacpp" && profile.os == crate::hardware::probe::Os::Linux {
            crate::engine::installer::install_llamacpp_on_init(selected, &profile, &data_dir)
                .await
                .with_context(|| format!("Engine installation failed for {}", selected.id))?
        } else {
            crate::engine::installer::install(selected, &profile, &data_dir)
                .await
                .with_context(|| format!("Engine installation failed for {}", selected.id))?
        };
    println!("  Method: {}", install_result.method_used);
    println!();

    println!("\n✓ LMForge initialized at {}", data_dir.display());
    Ok(())
}

/// Make sure `config.toml` exists, and that a `--data-dir` given to this init
/// is stored in it.
///
/// The stored `data_dir` makes every later `lmforge start` (manual, service,
/// autostart) resolve the same directory. It is install-time only and not
/// relocatable at runtime (it holds non-portable engine venvs), so this is the
/// single place that writes it.
fn ensure_config_file(config: &LmForgeConfig) -> Result<()> {
    let path = config.config_path();
    let data_dir = config
        .data_dir_override()
        .map(|dir| dir.to_string_lossy().to_string());

    // The other directories are stored only along with an explicit data dir.
    let mut pins = Vec::new();
    if let Some(dir) = data_dir.as_deref() {
        pins.push(("data_dir", dir));
        pins.extend(config.models_dir.as_deref().map(|d| ("models_dir", d)));
        pins.extend(config.catalogs_dir.as_deref().map(|d| ("catalogs_dir", d)));
    }
    if crate::config::global::write_default_if_absent(&path, &pins)
        .context("Failed to write the default config")?
    {
        println!("✓ Wrote default config: {}", path.display());
        return Ok(());
    }

    if data_dir.is_some() && config.data_dir != data_dir {
        if let Some(warning) = moved_data_dir(config, &path) {
            println!("⚠ {warning}");
        }
        let mut persisted = config.clone();
        persisted.data_dir = data_dir;
        persisted
            .save(config)
            .context("Failed to persist install-time data_dir to config")?;
        info!(path = %path.display(), "Pinned install-time data_dir into config.toml");
    }
    Ok(())
}

/// The config file belongs to every LMForge of this user, so a new data folder
/// moves the one that already runs.
fn moved_data_dir(config: &LmForgeConfig, path: &std::path::Path) -> Option<String> {
    let old = config.data_dir.as_deref()?;
    Some(format!(
        "{} used the data folder {old}; it now uses the new one. For a second, separate \
         LMForge, set it back and give this command its own file with --config.",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// Config as `main` builds it for `lmforge <args> init`.
    fn load(config_path: &std::path::Path, args: &[&str]) -> LmForgeConfig {
        let config_path = config_path.to_str().unwrap();
        let argv = [&["lmforge", "--config", config_path], args, &["init"]].concat();
        crate::config::load(&crate::cli::Cli::parse_from(argv)).unwrap()
    }

    #[test]
    fn init_writes_the_default_config_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        ensure_config_file(&load(&path, &[])).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("\n#port = 11430"), "{written}");
        assert_eq!(load(&path, &[]).data_dir, None);
    }

    #[test]
    fn init_leaves_an_existing_config_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "port = 9000 # mine\n").unwrap();
        ensure_config_file(&load(&path, &[])).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "port = 9000 # mine\n"
        );
    }

    #[test]
    fn first_init_with_a_data_dir_keeps_the_commented_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        ensure_config_file(&load(&path, &["--data-dir", "/srv/lmforge"])).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("\n#port = 11430"), "{written}");
        assert_eq!(load(&path, &[]).data_dir.as_deref(), Some("/srv/lmforge"));
    }

    #[test]
    fn a_data_dir_is_stored_in_an_existing_config_without_losing_its_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "port = 9000\n").unwrap();
        ensure_config_file(&load(&path, &["--data-dir", "/srv/lmforge"])).unwrap();
        let config = load(&path, &[]);
        assert_eq!(config.data_dir.as_deref(), Some("/srv/lmforge"));
        assert_eq!(config.port, 9000);
    }

    #[test]
    fn replacing_a_data_dir_names_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "data_dir = \"/srv/old\"\n").unwrap();
        let config = load(&path, &["--data-dir", "/srv/new"]);
        assert!(moved_data_dir(&config, &path).unwrap().contains("/srv/old"));

        std::fs::write(&path, "port = 9000\n").unwrap();
        assert_eq!(moved_data_dir(&load(&path, &[]), &path), None);
    }
}
