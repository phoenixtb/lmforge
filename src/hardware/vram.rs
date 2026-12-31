use std::time::Duration;

use tracing::{debug, info};

use super::probe::{GpuVendor, HardwareProfile};

/// Estimate usable VRAM based on hardware profile and platform heuristics.
///
/// Per SRS §3.2:
/// - Apple Silicon: `total_ram * gpu_fraction` (default 0.75) — unified memory
/// - NVIDIA: query via nvidia-smi, subtract 512 MB system overhead
/// - Otherwise: 0.0 (CPU-only)
pub fn estimate_vram(profile: &HardwareProfile) -> f32 {
    let vram = match profile.gpu_vendor {
        GpuVendor::Apple => estimate_apple_vram(profile),
        GpuVendor::Nvidia => estimate_nvidia_vram(),
        GpuVendor::Amd => estimate_amd_vram(),
        GpuVendor::Intel => estimate_intel_vram(profile),
        GpuVendor::None => 0.0,
    };

    debug!(gpu_vendor = ?profile.gpu_vendor, vram_gb = vram, "VRAM estimated");
    vram
}

/// Determine the quantization tier based on available VRAM and RAM.
///
/// Returns `None` when the system is below the minimum viable threshold for LLM inference.
/// Callers should surface a clear warning and let the user decide rather than attempting to
/// run a Q3 or lower model, which are difficult to find and produce poor output quality.
///
/// Minimum viable thresholds (Q4_K_S floor):
/// - GPU systems:    ≥ 3.0 GB VRAM  (e.g. RTX 3050 4 GB → 3.5 GB usable)
/// - CPU-only:       ≥ 8.0 GB RAM   (→ 4.0 GB effective at 50% budget)
///
/// For CPU-only systems (`vram_gb == 0`): 50% of RAM is used as the effective budget,
/// leaving headroom for OS, KV cache, and background processes.
pub fn quant_tier(vram_gb: f32, total_ram_gb: f32) -> Option<&'static str> {
    let effective_gb = if vram_gb > 0.0 {
        vram_gb
    } else {
        total_ram_gb * 0.5
    };

    if effective_gb >= 48.0 {
        Some("fp16") // Full precision — A6000, M2 Ultra 192 GB, or 96 GB+ RAM
    } else if effective_gb >= 24.0 {
        Some("Q8_0") // High quality — A10G / RTX 3090, or 48 GB+ RAM
    } else if effective_gb >= 8.0 {
        Some("Q4_K_M") // Recommended — RTX 3070/3080/4070, or 16 GB+ RAM
    } else if effective_gb >= 3.0 {
        Some("Q4_K_S") // Minimum viable — RTX 3050 4 GB, or 8 GB RAM
    } else {
        // Below minimum: < 3 GB VRAM or < 6 GB RAM.
        // Q3 models are hard to find and produce poor results. Return None
        // so the caller can warn the user and let them decide.
        None
    }
}

/// Get currently free VRAM in GB at the current moment.
///
/// Returns `None` when the underlying probe genuinely failed (e.g.
/// `nvidia-smi` missing/erroring/unparseable) — distinct from a *successful*
/// probe that measured 0 GB free. Before this distinction existed, a probe
/// failure and "the GPU is completely full" were indistinguishable, and both
/// silently degraded planning to `0.0` (i.e. CPU-only). Callers must treat
/// `None` as "we don't know" and apply their own fallback (see
/// `process_pool::memory_free_gb`'s ledger-estimate fallback), never as `0.0`.
///
/// Apple (unified memory via `sysinfo`), Intel (shared-RAM heuristic), and
/// `GpuVendor::None` (no GPU to probe) are effectively infallible and always
/// return `Some`.
pub fn get_free_vram(profile: &HardwareProfile) -> Option<f32> {
    let free_vram = match profile.gpu_vendor {
        GpuVendor::Apple => Some(get_free_apple_vram()),
        GpuVendor::Nvidia => get_free_nvidia_vram(),
        GpuVendor::Amd => get_free_amd_vram(),
        GpuVendor::Intel => Some(get_free_intel_vram(profile)),
        GpuVendor::None => Some(0.0),
    };
    debug!(gpu_vendor = ?profile.gpu_vendor, free_vram_gb = ?free_vram, "Free VRAM probed");
    free_vram
}

/// How long after boot a GPU that does not answer may still be on its way.
const DRIVER_MAY_BE_LOADING: Duration = Duration::from_secs(120);

/// Wait for the GPU driver when the machine has only just booted.
///
/// A service that starts at boot can get its first request before the driver
/// has loaded. llama.cpp then finds no GPU, runs the model on the CPU without
/// an error, and keeps it there until it is unloaded.
pub async fn wait_for_driver_after_boot(profile: &HardwareProfile) {
    let answers = || get_free_vram(profile).is_some();
    let uptime = || Duration::from_secs(sysinfo::System::uptime());
    let waited = wait_until_loaded(answers, uptime, Duration::from_millis(500)).await;
    if !waited.is_zero() {
        info!(?waited, gpu_vendor = ?profile.gpu_vendor, "Waited for the GPU driver after boot");
    }
}

async fn wait_until_loaded(
    answers: impl Fn() -> bool,
    uptime: impl Fn() -> Duration,
    pause: Duration,
) -> Duration {
    let started = tokio::time::Instant::now();
    while uptime() < DRIVER_MAY_BE_LOADING && !answers() {
        tokio::time::sleep(pause).await;
    }
    if started.elapsed() < pause {
        return Duration::ZERO;
    }
    started.elapsed()
}

/// Kept back from the free VRAM of NVIDIA and AMD GPUs for the system and driver.
const VRAM_PAD_GB: f32 = 0.5;

/// What [`get_free_vram`] leaves out of the free VRAM that an engine sees.
pub fn vram_pad_gb(vendor: GpuVendor) -> f32 {
    match vendor {
        GpuVendor::Nvidia | GpuVendor::Amd => VRAM_PAD_GB,
        _ => 0.0,
    }
}

/// Ledger-based fallback for [`get_free_vram`] returning `None` (probe
/// failure) on a box whose *identity* says GPU. Rather than silently
/// treating a failed probe as "0 GB free" (which degrades a healthy GPU box
/// to CPU-only planning), estimate free VRAM from the box's total capacity
/// minus what LMForge itself believes is currently resident — the same
/// bookkeeping the CPU-only residency path already relies on
/// (`estimate_model_vram` summed over active slots). Clamped to `>= 0.0`
/// since a stale/optimistic ledger must never go negative.
///
/// Pure function — the caller is responsible for logging the WARN that a
/// probe failure occurred; this only does the arithmetic.
pub fn vram_ledger_fallback(total_vram_gb: f32, resident_sum_gb: f32) -> f32 {
    (total_vram_gb - resident_sum_gb).max(0.0)
}

/// Host-RAM share (GB) of a model's footprint left resident in system RAM by
/// a partial GPU offload (`-ngl` < 99) on a discrete-GPU box.
///
/// llama.cpp's `-ngl` controls how many transformer layers are uploaded to
/// the GPU; anything not offloaded stays mmap'd / computed on the CPU in
/// host RAM. `ngl == 0` means the *entire* footprint sits in RAM (CPU-only
/// execution despite GPU identity); `ngl == 99` (LMForge's "fully offloaded"
/// sentinel) means nothing does; `1..=98` is a proportional partial offload.
/// The proportional case is deliberately linear in layer count — a rough but
/// serviceable approximation, since actual layer memory cost varies slightly
/// by position (embedding/output layers are heavier) but not enough to
/// justify a GGUF-geometry-aware model here.
pub fn host_ram_share_gb(footprint_gb: f32, ngl: u32) -> f32 {
    if ngl >= 99 {
        0.0
    } else if ngl == 0 {
        footprint_gb.max(0.0)
    } else {
        (footprint_gb * (1.0 - ngl as f32 / 99.0)).max(0.0)
    }
}

/// `measured_gb`, what free GPU memory fell by during a load, if it can be what
/// the model takes. It is not when it is less than the weights on the GPU: then
/// another program gave memory back meanwhile, or the probe has no live figure.
pub fn plausible_gpu_gb(measured_gb: f32, weights_gb: f32, ngl: u32) -> Option<f32> {
    let weights_on_gpu = weights_gb - host_ram_share_gb(weights_gb, ngl);
    (measured_gb > 0.0 && measured_gb >= weights_on_gpu).then_some(measured_gb)
}

// NOTE on Windows/WDDM: no static VRAM reserve is applied here. WDDM pages
// GPU allocations into shared system RAM based on its own heuristics — the
// 2026-07-06 spill incident happened while nvidia-smi still reported ample
// free VRAM, so a fixed reserve wouldn't have prevented it, while it *would*
// block legitimate small-model co-loads on tight cards. The real mitigations
// are the full-footprint admission gate (process_pool), the decode-speed
// spill sentinel (engine::throughput), and the user-side driver setting
// 'CUDA - Sysmem Fallback Policy = Prefer No Sysmem Fallback' surfaced by
// `lmforge init` / `lmforge doctor` and docs/dev/INSTALL_WINDOWS.md.

/// Estimate the VRAM required for a model (in GB)
pub fn estimate_model_vram(size_bytes: u64) -> f32 {
    let size_gb = size_bytes as f32 / (1024.0 * 1024.0 * 1024.0);
    size_gb * 1.2 // 1.2x heuristic for KV cache and context overhead
}

/// Structured per-load VRAM footprint estimate.
///
/// `base` (weights + KV + compute scratch) is the mandatory cost of serving the
/// model. `spec` is the *optional* speculative-decoding overhead (MTP rs cache /
/// draft head) — separable so the admission layer can degrade spec-dec to off
/// and still serve when only the base fits.
///
/// `calibrated_total_gb`, when present, is an empirically-measured total from a
/// prior successful load; the effective budget takes the larger of it and the
/// analytic sum so neither signal is ever under-budgeted.
#[derive(Debug, Clone, Copy, Default)]
pub struct VramFootprint {
    pub weights_gb: f32,
    pub kv_gb: f32,
    pub scratch_gb: f32,
    pub spec_gb: f32,
    pub calibrated_total_gb: Option<f32>,
}

impl VramFootprint {
    /// Mandatory cost: weights + KV + compute scratch (no spec-dec).
    pub fn base_gb(&self) -> f32 {
        (self.weights_gb + self.kv_gb + self.scratch_gb).max(0.0)
    }

    /// Analytic total including spec-dec overhead.
    pub fn analytic_total_gb(&self) -> f32 {
        self.base_gb() + self.spec_gb.max(0.0)
    }

    /// Total to budget for: the larger of the analytic sum and any measured
    /// calibration (conservative — never under-budget either signal).
    pub fn effective_total_gb(&self) -> f32 {
        match self.calibrated_total_gb {
            Some(m) => m.max(self.analytic_total_gb()),
            None => self.analytic_total_gb(),
        }
    }

    /// Legacy size-only fallback (weights + 20% for KV), used by engines that
    /// don't yet provide an analytic estimator and as a last-resort default.
    pub fn from_size_bytes(size_bytes: u64) -> Self {
        let w = size_bytes as f32 / (1024.0 * 1024.0 * 1024.0);
        Self {
            weights_gb: w,
            kv_gb: w * 0.2,
            scratch_gb: 0.0,
            spec_gb: 0.0,
            calibrated_total_gb: None,
        }
    }
}

/// RAM kept free for the OS, page cache, and per-model KV-cache growth on a
/// CPU-only host. The larger of a 1.5 GB floor and 20% of total RAM. This is the
/// safety margin that keeps model residency from invading what the OS needs.
fn cpu_os_reserve_gb(total_ram_gb: f32) -> f32 {
    (total_ram_gb * 0.20).max(1.5)
}

/// Hard cap on the *summed* footprint of co-resident model weights, as a
/// fraction of total RAM. Bounds residency even when the live `available` figure
/// is optimistic — llama.cpp mmaps the GGUF, so clean weight pages count as
/// reclaimable cache and inflate `available` until inference makes them hot.
fn cpu_model_cap_gb(total_ram_gb: f32) -> f32 {
    (total_ram_gb * 0.60).max(0.0)
}

/// Memory (GB) available to admit *another* model on a CPU-only host.
///
/// Safety-first admission control taking the tighter of two bounds:
/// - **Live**: current `available` RAM minus an OS reserve — never eat into what
///   the OS needs right now. This is the bound that prevents OOM; budgeting on
///   total RAM alone over-committed and destabilised the host.
/// - **Cap**: a fraction of total RAM minus the summed estimate of resident
///   models — bounds footprint when `available` is optimistic about mmap'd pages.
///
/// On memory-tight hosts (8 GB-class) this returns less than a model's need, so
/// the LRU evictor runs models *sequentially* rather than co-resident — the
/// correct trade-off when there isn't room for parallelism.
pub fn cpu_residency_free(available_gb: f32, resident_sum_gb: f32, total_ram_gb: f32) -> f32 {
    let by_live = available_gb - cpu_os_reserve_gb(total_ram_gb);
    let by_cap = cpu_model_cap_gb(total_ram_gb) - resident_sum_gb;
    by_live.min(by_cap).max(0.0)
}

/// Upper limits (GB) for what all loaded models take together, from
/// `[resources]` in the config. `None` = as much as is free.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MemoryLimits {
    pub gpu_gb: Option<f32>,
    pub system_gb: Option<f32>,
}

/// What `limit` leaves of `free_gb` when loaded models already take `used_gb`.
pub fn free_within_limit(free_gb: f32, limit: Option<f32>, used_gb: f32) -> f32 {
    limit.map_or(free_gb, |limit| free_gb.min((limit - used_gb).max(0.0)))
}

/// Installed system RAM in GB, as the OS sees it now.
pub fn total_system_ram_gb() -> f32 {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    sys.total_memory() as f32 / (1024.0 * 1024.0 * 1024.0)
}

/// Live free system RAM in GB. Memory-only refresh (not `new_all`, which also
/// enumerates every process) since this runs in the cold-load eviction loop.
pub fn free_system_ram_gb() -> f32 {
    use sysinfo::System;
    let mut sys = System::new();
    sys.refresh_memory();
    sys.available_memory() as f32 / (1024.0 * 1024.0 * 1024.0)
}

/// Apple Silicon: unified memory architecture.
/// Use 75% of total RAM as usable for GPU inference.
fn estimate_apple_vram(profile: &HardwareProfile) -> f32 {
    const DEFAULT_GPU_FRACTION: f32 = 0.75;
    profile.total_ram_gb * DEFAULT_GPU_FRACTION
}

/// Apple Silicon Free memory
fn get_free_apple_vram() -> f32 {
    use sysinfo::System;
    let mut sys = System::new_all();
    sys.refresh_memory();

    // On Mac, we just report fully available memory since unified handles it.
    sys.available_memory() as f32 / (1024.0 * 1024.0 * 1024.0)
}

/// NVIDIA: parse nvidia-smi for total GPU memory.
/// Subtract 512 MB for system/driver overhead.
fn estimate_nvidia_vram() -> f32 {
    // Try nvidia-smi
    if let Ok(output) = crate::util::subprocess::hidden("nvidia-smi")
        .args(["--query-gpu=memory.total", "--format=csv,noheader,nounits"])
        .output()
        && output.status.success()
        && let Ok(stdout) = String::from_utf8(output.stdout)
    {
        // nvidia-smi reports in MiB, may have multiple GPUs (one per line)
        // Take the first GPU's value
        if let Some(first_line) = stdout.lines().next()
            && let Ok(total_mib) = first_line.trim().parse::<f32>()
        {
            let total_gb = total_mib / 1024.0;
            let usable = (total_gb - 0.5).max(0.0); // subtract 512 MB overhead
            return usable;
        }
    }

    // Diagnose why nvidia-smi failed
    let smi_exists = std::process::Command::new("which")
        .arg("nvidia-smi")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if !smi_exists {
        tracing::warn!(
            "nvidia-smi not found in PATH. Install the NVIDIA driver utilities \
             (e.g. `sudo apt install nvidia-utils-535`) and re-run `lmforge init`. \
             Defaulting VRAM to 0.0 GB — GPU inference will not be configured."
        );
    } else {
        tracing::warn!(
            "nvidia-smi found but query failed — driver may not be loaded. \
             Try `nvidia-smi` in a terminal to diagnose. Defaulting VRAM to 0.0 GB."
        );
    }
    0.0
}

/// NVIDIA free memory. `None` when `nvidia-smi` is missing, errors, or emits
/// unparseable output — the caller must NOT treat that the same as "0 GB
/// free" (see [`get_free_vram`] doc).
fn get_free_nvidia_vram() -> Option<f32> {
    if let Ok(output) = crate::util::subprocess::hidden("nvidia-smi")
        .args(["--query-gpu=memory.free", "--format=csv,noheader,nounits"])
        .output()
        && output.status.success()
        && let Ok(stdout) = String::from_utf8(output.stdout)
        && let Some(first_line) = stdout.lines().next()
        && let Ok(free_mib) = first_line.trim().parse::<f32>()
    {
        let free_gb = free_mib / 1024.0;
        return Some((free_gb - VRAM_PAD_GB).max(0.0));
    }
    None
}

/// Windows AMD: read dedicated VRAM from Win32_VideoController.AdapterRAM.
#[cfg(target_os = "windows")]
fn windows_amd_adapter_ram_gb() -> Option<f32> {
    let output = crate::util::subprocess::hidden("powershell")
        .args([
            "-NoProfile",
            "-Command",
            r#"Get-CimInstance Win32_VideoController |
              Where-Object { $_.AdapterCompatibility -match 'AMD|Advanced Micro Devices' } |
              Select-Object -ExpandProperty AdapterRAM"#,
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    let mut max_gb = 0.0f32;
    for line in stdout.lines() {
        if let Ok(bytes) = line.trim().parse::<u64>()
            && bytes > 0
        {
            let gb = bytes as f32 / (1024.0 * 1024.0 * 1024.0);
            max_gb = max_gb.max(gb);
        }
    }
    if max_gb > 0.0 { Some(max_gb) } else { None }
}

/// AMD ROCm: parse rocm-smi for GPU memory.
fn estimate_amd_vram() -> f32 {
    #[cfg(target_os = "windows")]
    if let Some(vram) = windows_amd_adapter_ram_gb() {
        return vram;
    }

    // Try rocm-smi
    if let Ok(output) = crate::util::subprocess::hidden("rocm-smi")
        .args(["--showmeminfo", "vram"])
        .output()
        && output.status.success()
        && let Ok(stdout) = String::from_utf8(output.stdout)
    {
        // Parse "Total Memory (B): <bytes>" line
        for line in stdout.lines() {
            if line.contains("Total Memory")
                && let Some(bytes_str) = line.split(':').nth(1)
                && let Ok(bytes) = bytes_str.trim().parse::<f64>()
            {
                return (bytes / (1024.0 * 1024.0 * 1024.0)) as f32;
            }
        }
    }

    debug!("rocm-smi query failed, defaulting AMD VRAM to 0");
    0.0
}

/// Intel iGPU / Arc dGPU VRAM estimate.
///
/// Intel iGPUs share system RAM. Modern UEFIs allocate 1.5–2 GB as
/// "dedicated" graphics memory, but the actual ceiling is much higher
/// because the iGPU can grab any free system RAM dynamically. We treat
/// the budget the same way we treat Apple Silicon (unified memory) but
/// at a more conservative 50% of RAM, leaving headroom for the OS that
/// has to share the same memory pool.
///
/// Discrete Arc dGPUs would ideally report their own VRAM via Intel's
/// XPU-SMI, but we don't depend on that tooling — fall back to the
/// shared-RAM heuristic which is the safer floor.
fn estimate_intel_vram(profile: &HardwareProfile) -> f32 {
    const INTEL_SHARED_FRACTION: f32 = 0.5;
    (profile.total_ram_gb * INTEL_SHARED_FRACTION).max(0.0)
}

/// Intel iGPU free memory — same heuristic as the total estimate, scaled
/// by currently-free system RAM rather than total.
fn get_free_intel_vram(profile: &HardwareProfile) -> f32 {
    use sysinfo::System;
    let mut sys = System::new_all();
    sys.refresh_memory();
    let free_ram_gb = sys.available_memory() as f32 / (1024.0 * 1024.0 * 1024.0);
    const INTEL_SHARED_FRACTION: f32 = 0.5;
    let cap = profile.total_ram_gb * INTEL_SHARED_FRACTION;
    free_ram_gb.min(cap).max(0.0)
}

/// AMD ROCm free memory. `None` when neither the Windows CIM path nor
/// `rocm-smi` yields a usable reading — see [`get_free_vram`] doc for why
/// this must not collapse to `0.0`.
fn get_free_amd_vram() -> Option<f32> {
    #[cfg(target_os = "windows")]
    if let Some(total) = windows_amd_adapter_ram_gb() {
        // AdapterRAM is total dedicated memory; no free-memory API without ADL.
        // Return total minus a conservative OS/driver pad.
        return Some((total - VRAM_PAD_GB).max(0.0));
    }

    if let Ok(output) = crate::util::subprocess::hidden("rocm-smi")
        .args(["--showmeminfo", "vram"])
        .output()
        && output.status.success()
        && let Ok(stdout) = String::from_utf8(output.stdout)
    {
        let mut total = 0.0;
        let mut used = 0.0;
        for line in stdout.lines() {
            if line.contains("Total Memory") {
                if let Some(bytes_str) = line.split(':').nth(1)
                    && let Ok(bytes) = bytes_str.trim().parse::<f64>()
                {
                    total = bytes / (1024.0 * 1024.0 * 1024.0);
                }
            } else if line.contains("Total Used Memory")
                && let Some(bytes_str) = line.split(':').nth(1)
                && let Ok(bytes) = bytes_str.trim().parse::<f64>()
            {
                used = bytes / (1024.0 * 1024.0 * 1024.0);
            }
        }
        if total > 0.0 {
            return Some(((total - used) as f32 - VRAM_PAD_GB).max(0.0));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_load_right_after_boot_waits_for_the_driver() {
        let started = tokio::time::Instant::now();
        let uptime = || Duration::from_secs(5) + started.elapsed();
        let answers = || started.elapsed() >= Duration::from_secs(3);
        let waited = wait_until_loaded(answers, uptime, Duration::from_millis(500)).await;
        assert_eq!(waited, Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_gpu_that_never_answers_is_waited_for_only_after_boot() {
        let started = tokio::time::Instant::now();
        let uptime = || Duration::from_secs(5) + started.elapsed();
        let waited = wait_until_loaded(|| false, uptime, Duration::from_millis(500)).await;
        assert_eq!(waited, Duration::from_secs(115));

        let long_ago = || Duration::from_secs(3_600);
        let waited = wait_until_loaded(|| false, long_ago, Duration::from_millis(500)).await;
        assert_eq!(waited, Duration::ZERO);
    }
    use crate::hardware::probe::{Arch, Os};

    fn make_profile(gpu: GpuVendor, ram_gb: f32) -> HardwareProfile {
        HardwareProfile {
            os: Os::Darwin,
            arch: Arch::Aarch64,
            gpu_vendor: gpu,
            unified_mem: gpu == GpuVendor::Apple,
            total_ram_gb: ram_gb,
            cpu_cores: 10,
            cpu_model: "Test".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_apple_vram_48gb() {
        let profile = make_profile(GpuVendor::Apple, 48.0);
        let vram = estimate_apple_vram(&profile);
        assert!((vram - 36.0).abs() < 0.01, "48 * 0.75 = 36.0, got {}", vram);
    }

    #[test]
    fn test_apple_vram_16gb() {
        let profile = make_profile(GpuVendor::Apple, 16.0);
        let vram = estimate_apple_vram(&profile);
        assert!((vram - 12.0).abs() < 0.01, "16 * 0.75 = 12.0, got {}", vram);
    }

    #[test]
    fn test_no_gpu_vram_zero() {
        let profile = make_profile(GpuVendor::None, 32.0);
        let vram = estimate_vram(&profile);
        assert_eq!(vram, 0.0);
    }

    // --- CPU-only residency admission control (multi-model co-load) ---

    #[test]
    fn cpu_residency_live_bound_binds_when_tight() {
        // 9.6 GB box, only 3 GB available, 1 GB resident.
        // live: 3 - max(1.5, 1.92) = 1.08 ; cap: 5.76 - 1 = 4.76 ; min = 1.08.
        // The live bound (OOM guard) wins on a memory-tight host.
        assert!((cpu_residency_free(3.0, 1.0, 9.6) - 1.08).abs() < 1e-2);
    }

    #[test]
    fn cpu_residency_cap_bound_binds_when_available_optimistic() {
        // 12 GB box, 11 GB "available" (mmap pages look reclaimable), 6 GB resident.
        // live: 11 - 2.4 = 8.6 ; cap: 7.2 - 6 = 1.2 ; min = 1.2.
        // The footprint cap wins, bounding residency despite a rosy `available`.
        assert!((cpu_residency_free(11.0, 6.0, 12.0) - 1.2).abs() < 1e-2);
    }

    #[test]
    fn a_limit_only_ever_lowers_what_is_free() {
        assert_eq!(free_within_limit(10.0, None, 3.0), 10.0);
        assert_eq!(free_within_limit(10.0, Some(20.0), 3.0), 10.0);
        assert_eq!(free_within_limit(10.0, Some(8.0), 3.0), 5.0);
        assert_eq!(free_within_limit(10.0, Some(8.0), 9.0), 0.0);
    }

    #[test]
    fn cpu_residency_free_never_negative() {
        // Starved box: both bounds go negative → clamps to 0, never OOMs.
        assert_eq!(cpu_residency_free(1.0, 10.0, 8.0), 0.0);
    }

    #[test]
    fn cpu_residency_allows_small_coload_with_headroom() {
        // 12 GB box, 8 GB available, embed (~0.72 GB) resident → chat (~1.8 GB)
        // must co-load. Regression for the no-GPU co-load bug.
        let free = cpu_residency_free(8.0, estimate_model_vram(640_000_000), 12.0);
        assert!(free >= 1.8, "expected chat to co-load, got {free}");
    }

    #[test]
    fn cpu_residency_forces_sequential_on_8gb_box() {
        // 8 GB target machine under real pressure (~3 GB available), chat
        // (~1.8 GB) resident → a second ~1.8 GB model must NOT co-load.
        // live: 3 - 1.6 = 1.4 < 1.8 → evictor falls back to sequential.
        let free = cpu_residency_free(3.0, estimate_model_vram(1_600_000_000), 8.0);
        assert!(free < 1.8, "8 GB box must run sequentially, got {free}");
    }

    #[test]
    fn no_gpu_free_vram_stays_zero_for_offload_planner() {
        // The offload planner still sees 0 VRAM on a CPU box; only the residency
        // admission control diverges (RAM-based). GpuVendor::None is
        // infallible — always Some(0.0), never a probe failure.
        let p = make_profile(GpuVendor::None, 32.0);
        assert_eq!(
            get_free_vram(&p),
            Some(0.0),
            "CPU VRAM must stay Some(0.0) for the offload planner"
        );
        assert!(cpu_residency_free(20.0, 0.0, p.total_ram_gb) > 0.0);
    }

    // --- Option<f32> probe-failure semantics (P1b) ---

    #[test]
    fn vram_ledger_fallback_subtracts_resident_and_clamps() {
        assert!((vram_ledger_fallback(16.0, 6.0) - 10.0).abs() < 1e-6);
        // Never negative even when the ledger over-counts residency.
        assert_eq!(vram_ledger_fallback(4.0, 10.0), 0.0);
    }

    #[test]
    fn vram_ledger_fallback_zero_resident_returns_total() {
        assert_eq!(vram_ledger_fallback(24.0, 0.0), 24.0);
    }

    #[test]
    fn host_ram_share_full_offload_is_zero() {
        assert_eq!(host_ram_share_gb(8.0, 99), 0.0);
    }

    #[test]
    fn host_ram_share_zero_ngl_is_full_footprint() {
        assert_eq!(host_ram_share_gb(8.0, 0), 8.0);
    }

    #[test]
    fn host_ram_share_partial_ngl_is_proportional() {
        // ngl=49 of 99 layers offloaded → ~50.5% stays in RAM.
        let share = host_ram_share_gb(9.9, 49);
        let expected = 9.9 * (1.0 - 49.0 / 99.0);
        assert!((share - expected).abs() < 1e-4, "got {share}");
        // Sanity: strictly between 0 and the full footprint.
        assert!(share > 0.0 && share < 9.9);
    }

    #[test]
    fn host_ram_share_never_negative() {
        assert_eq!(host_ram_share_gb(-5.0, 0), 0.0);
        assert_eq!(host_ram_share_gb(-5.0, 50), 0.0);
    }

    #[test]
    fn a_measured_size_below_the_weights_on_the_gpu_is_not_believed() {
        assert_eq!(plausible_gpu_gb(8.4, 2.4, 99), Some(8.4));
        assert_eq!(plausible_gpu_gb(1.0, 2.4, 99), None);
        assert_eq!(plausible_gpu_gb(-1.0, 2.4, 99), None);
        // Half of the layers are on the GPU, so half of the weights is enough.
        assert_eq!(plausible_gpu_gb(1.5, 2.4, 49), Some(1.5));
        assert_eq!(plausible_gpu_gb(0.0, 2.4, 0), None, "nothing measured");
    }

    // --- quant_tier tests (GPU path: vram > 0) ---

    #[test]
    fn test_quant_tier_48gb() {
        assert_eq!(quant_tier(48.0, 64.0), Some("fp16"));
    }

    #[test]
    fn test_quant_tier_24gb() {
        assert_eq!(quant_tier(24.0, 64.0), Some("Q8_0"));
    }

    #[test]
    fn test_quant_tier_12gb() {
        assert_eq!(quant_tier(12.0, 32.0), Some("Q4_K_M"));
    }

    #[test]
    fn test_quant_tier_8gb() {
        assert_eq!(quant_tier(8.0, 32.0), Some("Q4_K_M")); // exactly at 8 GB threshold
    }

    #[test]
    fn test_quant_tier_4gb_vram() {
        // RTX 3050 4GB → ~3.5 GB usable → Q4_K_S (4-bit minimum)
        assert_eq!(quant_tier(3.5, 24.0), Some("Q4_K_S"));
        assert_eq!(quant_tier(4.0, 24.0), Some("Q4_K_S"));
    }

    #[test]
    fn test_quant_tier_below_minimum_vram() {
        // < 3 GB VRAM → below minimum → None (no Q3 recommendation)
        assert_eq!(quant_tier(2.0, 8.0), None);
        assert_eq!(quant_tier(1.0, 4.0), None);
    }

    // --- quant_tier tests (CPU-only path: vram == 0, RAM-based) ---

    #[test]
    fn test_quant_tier_cpu_only_24gb_ram() {
        // 24 GB RAM → 12 GB effective → Q4_K_M
        assert_eq!(quant_tier(0.0, 24.0), Some("Q4_K_M"));
    }

    #[test]
    fn test_quant_tier_cpu_only_16gb_ram() {
        // 16 GB RAM → 8 GB effective → Q4_K_M
        assert_eq!(quant_tier(0.0, 16.0), Some("Q4_K_M"));
    }

    #[test]
    fn test_quant_tier_cpu_only_8gb_ram() {
        // 8 GB RAM → 4 GB effective → Q4_K_S (minimum viable)
        assert_eq!(quant_tier(0.0, 8.0), Some("Q4_K_S"));
    }

    #[test]
    fn test_quant_tier_cpu_only_below_minimum() {
        // < 8 GB RAM → below minimum → None (warn user, don't recommend Q3)
        // 5 GB RAM → 2.5 GB effective → below 3.0 GB threshold → None
        assert_eq!(quant_tier(0.0, 5.0), None);
        assert_eq!(quant_tier(0.0, 4.0), None);
    }
}
