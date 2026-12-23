//! `lmforge doctor` — single-shot diagnostics for hardware + engine state.
//!
//! Designed to answer the "why is this slow / why does it crash on first
//! chat?" questions without booting the daemon. Read-only by design;
//! never mutates `~/.lmforge/`. Mirrors the same data the
//! `/lf/status` HTTP endpoint surfaces so the UI and the CLI can be
//! reconciled at a glance.

use anyhow::Result;

use crate::config::LmForgeConfig;
use crate::engine::variant::{self, LlamaVariant, VariantState};
use crate::hardware::{self, probe::HardwareProfile};

pub async fn run(config: &LmForgeConfig) -> Result<()> {
    let data_dir = config.data_dir();
    let profile = hardware::detect().unwrap_or_default();
    let variant_state = scan_variants(&data_dir, &profile);
    let active = variant::select(&profile, &variant_state);

    println!("lmforge doctor");
    println!("──────────────────────────────────────────────────────────────");
    print_hardware(&profile);
    print_live_vram_probe_check(&profile);
    println!();
    print_engine_state(&profile, &data_dir, active, &variant_state);
    print_shared_libs(&data_dir, active).await;
    print_active_engine_gate(&profile, &data_dir);
    println!();
    print_runtime_hints(&profile, active);
    print_service();
    print_reranker_heads(config);
    Ok(())
}

/// Installed GGUF rerankers without a usable classification head — chiefly
/// Qwen3-Reranker pulled from the pre-0.3.0 catalog (mradermacher conversions),
/// which llama.cpp scores as a constant. Silent when every reranker is fine.
fn print_reranker_heads(config: &LmForgeConfig) {
    let Ok(index) = crate::model::index::ModelIndex::load(&config.data_dir(), &config.models_dir())
    else {
        return;
    };
    let defective = crate::model::rerank_head::defective_gguf_rerankers(&index);
    if defective.is_empty() {
        return;
    }
    println!();
    println!("Rerankers — unusable GGUF installs");
    for (id, defect) in defective {
        println!("  ✗ {id}: {defect}");
        println!("    {}", crate::model::rerank_head::repull_hint(&id));
    }
}

/// P1c hardening check: when the hardware identity records a GPU vendor, a
/// live free-VRAM probe failure means the engine layer's admission control
/// will silently fall back to a ledger estimate at best, or degrade planning
/// entirely at worst — surfaces it here so operators catch a broken
/// `nvidia-smi` / driver environment before a load fails or misbehaves at
/// runtime rather than after.
fn print_live_vram_probe_check(profile: &HardwareProfile) {
    use crate::hardware::probe::GpuVendor;
    if profile.gpu_vendor == GpuVendor::None {
        return;
    }
    if crate::hardware::vram::get_free_vram(profile).is_none() {
        println!(
            "  ⚠ GPU in profile but live probe failed — engines would degrade; \
             check nvidia-smi in the daemon's environment"
        );
    }
}

/// Report the version gate for the registry-selected active engine. Only prints
/// when the engine declares a validated range (today: oMLX on Apple Silicon),
/// so existing llama.cpp output is unchanged. Catches Homebrew drift onto a
/// broken build (e.g. the oMLX 0.4.0–0.4.3 Qwen3-VL crash, jundot/omlx#1685).
fn print_active_engine_gate(profile: &HardwareProfile, data_dir: &std::path::Path) {
    use crate::engine::installer;
    use crate::engine::registry::{EngineRegistry, version_in_range};

    // Honour the user's engines.toml override, like every other call site.
    let user_engines = data_dir.join("engines.toml");
    let override_path = user_engines.exists().then_some(user_engines.as_path());
    let Ok(registry) = EngineRegistry::load(override_path) else {
        return;
    };
    let Ok(engine) = registry.select(profile) else {
        return;
    };
    let Some(range) = installer::format_validated_range(engine) else {
        return;
    };

    // Residency mode for informational display.
    let residency_label =
        if engine.id == "omlx" && std::env::var("LMFORGE_OMLX_SHARED").as_deref() != Ok("0") {
            "SharedServer (one omlx serve, native LRU)"
        } else {
            "ProcessPool (per-model process, LMForge LRU)"
        };

    println!();
    println!("Engine — {} (active, version-gated)", engine.name);
    println!("  pinned/tested     : {}", engine.version);
    println!("  validated_range   : {range}");
    println!("  residency         : {residency_label}");

    match installer::engine_installed_version(engine) {
        Some(installed) => {
            let ok = version_in_range(
                &installed,
                engine.min_version.as_deref(),
                engine.max_version.as_deref(),
            );
            println!("  installed         : {installed}");
            println!(
                "  version_gate      : {}",
                if ok { "ok" } else { "OUT OF RANGE" }
            );
            if !ok {
                println!();
                println!(
                    "  ⚠ {} {installed} is outside the validated range ({range}).",
                    engine.name
                );
                println!("    {}", installer::version_gate_remediation(engine));
            }
        }
        None => {
            println!(
                "  installed         : (not detected — `{}` not runnable)",
                engine.start_cmd
            );
            println!("    {}", installer::version_gate_remediation(engine));
        }
    }
}

fn print_hardware(profile: &HardwareProfile) {
    println!("Hardware");
    println!(
        "  os                : {:?} ({:?})",
        profile.os, profile.os_family
    );
    println!("  arch              : {:?}", profile.arch);
    println!(
        "  gpu               : {:?}{}",
        profile.gpu_vendor,
        if profile.gpu_count > 1 {
            format!(" x{}", profile.gpu_count)
        } else {
            String::new()
        },
    );
    match profile.compute_cap {
        Some((maj, min)) => println!("  compute_cap       : sm_{maj}{min}  ({maj}.{min})"),
        None => println!("  compute_cap       : (none)"),
    }
    println!("  vram_gb           : {:.1}", profile.vram_gb);
    println!(
        "  ram_gb            : {:.1}{}",
        profile.total_ram_gb,
        if profile.unified_mem {
            " (unified)"
        } else {
            ""
        }
    );
    println!(
        "  cpu               : {} ({} cores)",
        profile.cpu_model, profile.cpu_cores
    );

    if profile.gpu_vendor == crate::hardware::probe::GpuVendor::Nvidia {
        let runtime = profile
            .cuda_runtime_version
            .as_deref()
            .unwrap_or("(unknown)");
        let driver_str = profile
            .cuda_driver_version
            .as_deref()
            .unwrap_or("(unknown)");
        let driver_tuple = profile.driver_tuple;
        println!("  cuda_runtime      : {runtime}");
        println!("  cuda_driver       : {driver_str}");

        // Floors comparison — surfaces the most common UX failure mode
        // (Ubuntu 22.04 LTS ships r535 by default; users wonder why no CUDA).
        let drv = driver_tuple.unwrap_or((0, 0, 0));
        let cuda12_ok = drv >= variant::CUDA12_DRIVER_MIN;
        let cuda13_ok = drv >= variant::CUDA13_DRIVER_MIN;
        println!(
            "  cuda12_eligible   : {}  (floor: {}.{}.{:02})",
            yesno(cuda12_ok),
            variant::CUDA12_DRIVER_MIN.0,
            variant::CUDA12_DRIVER_MIN.1,
            variant::CUDA12_DRIVER_MIN.2,
        );
        println!(
            "  cuda13_eligible   : {}  (floor: {}.{}.{:02})",
            yesno(cuda13_ok),
            variant::CUDA13_DRIVER_MIN.0,
            variant::CUDA13_DRIVER_MIN.1,
            variant::CUDA13_DRIVER_MIN.2,
        );
    }
    println!(
        "  vulkan_loader     : {}",
        yesno(probe_vulkan_loader(profile.os))
    );
}

fn print_engine_state(
    profile: &HardwareProfile,
    data_dir: &std::path::Path,
    active: LlamaVariant,
    state: &VariantState,
) {
    println!("Engine — llama.cpp");
    println!(
        "  variants_dir      : {}/engines/llamacpp/variants/",
        data_dir.display()
    );

    for v in [
        LlamaVariant::Cuda12,
        LlamaVariant::Cuda13,
        LlamaVariant::Vulkan,
        LlamaVariant::Cpu,
    ] {
        let installed = matches!(
            (v, state),
            (
                LlamaVariant::Cuda12,
                VariantState {
                    cuda12_installed: true,
                    ..
                }
            ) | (
                LlamaVariant::Cuda13,
                VariantState {
                    cuda13_installed: true,
                    ..
                }
            ) | (
                LlamaVariant::Vulkan,
                VariantState {
                    vulkan_installed: true,
                    ..
                }
            ) | (
                LlamaVariant::Cpu,
                VariantState {
                    cpu_installed: true,
                    ..
                }
            )
        );
        let marker = if v == active { "  ◀ ACTIVE" } else { "" };
        let refuse = if !installed {
            match variant::refuse_reason(v, profile) {
                Ok(()) => {
                    "  (install with: lmforge engine install llamacpp --variant ".to_string()
                        + v.as_str()
                        + ")"
                }
                Err(reason) => format!("  ({reason})"),
            }
        } else {
            String::new()
        };
        let label = format!("variant {v}");
        println!(
            "  {label:<18}: {}{marker}{}",
            if installed { "installed" } else { "missing" },
            refuse
        );
    }

    // Legacy flat layout — `<data_dir>/engines/llama-server`. Still used by
    // existing installs until C-3 ports them to the variant tree.
    let legacy = data_dir.join("engines").join("llama-server");
    if legacy.is_file() {
        println!(
            "  legacy_binary     : {}  (pre-v0.2.0 layout)",
            legacy.display()
        );
    }

    if let Ok(manifest) = variant::Manifest::embedded() {
        println!("  manifest_tag      : {}", manifest.llamacpp_tag);
        println!(
            "  manifest_ready    : {}{}",
            yesno(manifest.is_ready()),
            if manifest.is_ready() {
                ""
            } else {
                "  (sha256 placeholders — CI dispatch pending)"
            }
        );
    }
}

fn print_runtime_hints(profile: &HardwareProfile, active: LlamaVariant) {
    println!("Runtime");
    let env_override = std::env::var("LMFORGE_LLAMACPP_VARIANT").ok();
    if let Some(v) = env_override.as_deref() {
        println!("  LMFORGE_LLAMACPP_VARIANT = {v}  (env override active)");
    } else {
        println!("  LMFORGE_LLAMACPP_VARIANT = (unset)");
    }
    println!("  active_variant    : {active}");

    // Windows NVIDIA: WDDM's silent sysmem fallback degrades llama.cpp decode
    // 4-6x under VRAM pressure and has corrupted engine output on Blackwell
    // (610.x driver, 2026-07-06 incident). The policy is only settable in the
    // NVIDIA Control Panel, so surface it as a recommendation.
    if profile.os == crate::hardware::probe::Os::Windows
        && profile.gpu_vendor == crate::hardware::probe::GpuVendor::Nvidia
    {
        println!();
        println!(
            "  ℹ Recommended: NVIDIA Control Panel → Manage 3D Settings → \
             'CUDA - Sysmem Fallback Policy' → 'Prefer No Sysmem Fallback'.\n    \
             Default policy silently pages VRAM into system RAM under pressure, \
             which slows inference 4-6x and can corrupt engine output on some \
             driver/GPU combinations."
        );
    }

    // Hint specifically for the most common failure: Linux NVIDIA below
    // the cuda12 driver floor.
    if profile.os == crate::hardware::probe::Os::Linux
        && profile.gpu_vendor == crate::hardware::probe::GpuVendor::Nvidia
        && profile.driver_tuple.unwrap_or((0, 0, 0)) < variant::CUDA12_DRIVER_MIN
    {
        println!();
        println!(
            "  ⚠ NVIDIA driver is below the CUDA12 floor ({maj}.{min}.{patch:02}). \
             You will run on Vulkan, which is 15–25% slower than CUDA on consumer Blackwell.\n  \
             Fix: `sudo apt install nvidia-driver-570` (Ubuntu) or your distro's equivalent, \
             then re-run `lmforge engine install llamacpp --variant cuda12`.",
            maj = variant::CUDA12_DRIVER_MIN.0,
            min = variant::CUDA12_DRIVER_MIN.1,
            patch = variant::CUDA12_DRIVER_MIN.2,
        );
    }
}

/// Host libraries the active llama.cpp build needs but the loader cannot find
/// (Linux). The engine directory is the one the spawn path resolves: the
/// active variant's tree, else the legacy flat `<data_dir>/engines/`.
async fn print_shared_libs(data_dir: &std::path::Path, active: LlamaVariant) {
    use crate::engine::shared_libs;
    if !cfg!(target_os = "linux") {
        return;
    }
    let variant_dir = crate::engine::installer::variant_install_dir(data_dir, active);
    let dir = if variant_dir.join("llama-server").is_file() {
        variant_dir
    } else {
        data_dir.join("engines")
    };
    match shared_libs::missing_shared_libs(&dir).await {
        Ok(missing) if missing.is_empty() => println!("  shared_libs       : all resolved"),
        Ok(missing) => {
            println!("  shared_libs       : {} missing", missing.len());
            let os_release = shared_libs::host_os_release();
            for line in shared_libs::describe(&missing, os_release.as_deref()) {
                println!("    ✗ {line}");
            }
        }
        Err(e) => println!("  shared_libs       : not checked ({e})"),
    }
}

/// Linux user service: whether it is installed, running, and starts at boot
/// (linger, ADR-010). Silent elsewhere and when no service is installed.
fn print_service() {
    #[cfg(target_os = "linux")]
    {
        if !crate::cli::service::is_service_installed() {
            return;
        }
        let active = std::process::Command::new("systemctl")
            .args(["--user", "is-active", "lmforge.service"])
            .stdin(std::process::Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let (uid, user) = crate::cli::linger::current_user();
        println!();
        println!("Service — systemd user unit");
        println!("  lmforge.service   : {active}");
        println!(
            "  linger            : {}",
            crate::cli::linger::status_value(crate::cli::linger::linger_state(uid, &user), &user)
        );
    }
}

fn scan_variants(data_dir: &std::path::Path, profile: &HardwareProfile) -> VariantState {
    crate::engine::installer::scan_variant_state(data_dir, profile)
}

fn yesno(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

/// Mirror of `installer::vulkan_loader_available` so `doctor` doesn't
/// have to bring that internal helper into scope. Kept deliberately
/// minimal — full preflight lives in the installer.
fn probe_vulkan_loader(os: crate::hardware::probe::Os) -> bool {
    use crate::hardware::probe::Os;
    match os {
        Os::Linux => {
            for p in &[
                "/usr/lib/x86_64-linux-gnu/libvulkan.so.1",
                "/usr/lib64/libvulkan.so.1",
                "/usr/lib/libvulkan.so.1",
                "/usr/lib/aarch64-linux-gnu/libvulkan.so.1",
            ] {
                if std::path::Path::new(p).exists() {
                    return true;
                }
            }
            // ldconfig fallback — covers distros where libvulkan lives elsewhere.
            if let Ok(output) = std::process::Command::new("ldconfig").arg("-p").output()
                && let Ok(s) = String::from_utf8(output.stdout)
            {
                return s.contains("libvulkan.so.1");
            }
            false
        }
        Os::Windows => {
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
            std::path::Path::new(&format!("{root}\\System32\\vulkan-1.dll")).exists()
        }
        _ => true,
    }
}
