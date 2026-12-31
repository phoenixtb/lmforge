/** Memory limits of the engine: `[resources]` in its config (ADR-015). */

import type { HardwareProfile, LfConfig, ModelSlot, SysStats } from '#lib/api.ts';

export type Limits = { gpu: number | null; system: number | null };

type Resources = { max_gpu_memory_gb?: number | null; max_system_memory_gb?: number | null };
const resources = (config: LfConfig) => (config.resources ?? {}) as Resources;

/** The daemon keeps limits with less precision than JSON shows: 11.1 arrives as 11.100000381469727. */
const tidy = (gb: number | null | undefined) => (gb == null ? null : Number(gb.toPrecision(6)));

export function limitsOf(config: LfConfig): Limits {
  const { max_gpu_memory_gb, max_system_memory_gb } = resources(config);
  return { gpu: tidy(max_gpu_memory_gb), system: tidy(max_system_memory_gb) };
}

export const withLimits = (config: LfConfig, { gpu, system }: Limits): LfConfig => ({
  ...config,
  resources: { ...resources(config), max_gpu_memory_gb: gpu, max_system_memory_gb: system },
});

/** What the user typed: a limit in GB, `null` for none, or `undefined` if it is not a limit. */
export function parseLimit(text: string): number | null | undefined {
  const typed = text.trim().replace(',', '.');
  if (!typed) return null;
  const gb = /^\d+(\.\d+)?$/.test(typed) ? Number(typed) : 0;
  return gb > 0 ? gb : undefined;
}

/** Why limits have no effect on this engine, or null if they work. */
export function whyNoLimits(config: LfConfig, engineId: string): string | null {
  // Only versions before 0.3.1 have this setting. They store limits and ignore them.
  if ('max_gpu_memory_fraction' in resources(config)) {
    return 'This engine is older than version 0.3.1 and ignores memory limits. Update it to use them.';
  }
  if (engineId && engineId !== 'llamacpp') {
    return `Memory limits work with llama.cpp only. This machine runs ${engineId}, which manages its memory itself.`;
  }
  return null;
}

export type Memory = { total: number; free: number | null };

/** The machine's memory in GB. `gpu` is null without a GPU. */
export function memoryOf(
  hardware: HardwareProfile,
  now: SysStats | null,
): { gpu: Memory | null; system: Memory } {
  const { mem_total_mb: total, mem_used_mb: used } = now?.gpu ?? {};
  // `vram_gb` leaves out what is kept back for the driver, so it can be less than what is free.
  const measured =
    !hardware.unified_mem && total != null && used != null
      ? { total: total / 1024, free: Math.max(total - used, 0) / 1024 }
      : null;
  return {
    gpu:
      hardware.gpu_vendor && hardware.gpu_vendor !== 'none'
        ? (measured ?? { total: hardware.vram_gb, free: null })
        : null,
    system: { total: now?.mem_total_gb ?? hardware.total_ram_gb, free: now?.mem_avail_gb ?? null },
  };
}

export type GpuUse = {
  total: number;
  models: number;
  /** Null where the machine does not tell what other programs use. */
  others: number | null;
  free: number;
};

/** Who uses the GPU memory, in GB. Null without a GPU. */
export function gpuUse(slots: ModelSlot[], hardware: HardwareProfile | null, now: SysStats | null): GpuUse | null {
  const gpu = hardware && memoryOf(hardware, now).gpu;
  if (!gpu) return null;
  const { total, free } = gpu;
  const models = slots.reduce((sum, slot) => sum + (slot.vram_est_gb ?? 0), 0);
  return free === null
    ? { total, models, others: null, free: Math.max(total - models, 0) }
    : { total, models, others: Math.max(total - free - models, 0), free };
}
