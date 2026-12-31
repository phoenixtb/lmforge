import { describe, expect, it } from 'vitest';
import type { HardwareProfile, ModelSlot, SysStats } from '#lib/api.ts';
import { gpuUse, limitsOf, memoryOf, parseLimit, whyNoLimits, withLimits } from './memory';

describe('parseLimit', () => {
  it.each([['', null], ['  ', null], ['8', 8], [' 11.5 ', 11.5], ['11,5', 11.5]])('takes %j as %j', (text, gb) => {
    expect(parseLimit(text)).toBe(gb);
  });
  it.each(['0', '0.0', '-3', 'ten', '1e3', '1.2.3', 'NaN', 'Infinity'])('refuses %j', (text) => {
    expect(parseLimit(text)).toBeUndefined();
  });
});

it('shows a limit as it was typed', () => {
  expect(limitsOf({ resources: { max_gpu_memory_gb: 11.100000381469727 } })).toEqual({ gpu: 11.1, system: null });
  expect(limitsOf({})).toEqual({ gpu: null, system: null });
});

it('changes the limits and nothing else', () => {
  const config = { port: 11430, resources: { request_queue_size: 32, max_gpu_memory_gb: 8 } };
  expect(withLimits(config, { gpu: null, system: 24 })).toEqual({
    port: 11430,
    resources: { request_queue_size: 32, max_gpu_memory_gb: null, max_system_memory_gb: 24 },
  });
});

it('says why limits have no effect', () => {
  const current = { resources: { max_gpu_memory_gb: null } };
  expect(whyNoLimits(current, 'llamacpp')).toBeNull();
  expect(whyNoLimits(current, '')).toBeNull();
  expect(whyNoLimits(current, 'omlx')).toContain('omlx');
  expect(whyNoLimits({ resources: { max_gpu_memory_fraction: 0.75 } }, 'llamacpp')).toContain('older than version 0.3.1');
});

describe('memoryOf', () => {
  const machine = { gpu_vendor: 'nvidia', vram_gb: 15.5, total_ram_gb: 24, unified_mem: false } as HardwareProfile;
  const now = { mem_total_gb: 24, mem_avail_gb: 20, gpu: { mem_total_mb: 16384, mem_used_mb: 4096 } } as SysStats;

  it('tells what is there and what is free', () => {
    expect(memoryOf(machine, now)).toEqual({ gpu: { total: 16, free: 12 }, system: { total: 24, free: 20 } });
  });
  it('knows the size without live numbers', () => {
    expect(memoryOf(machine, null)).toEqual({ gpu: { total: 15.5, free: null }, system: { total: 24, free: null } });
  });
  it('gives the shared memory of a Mac no free GPU part', () => {
    expect(memoryOf({ ...machine, unified_mem: true }, now).gpu).toEqual({ total: 15.5, free: null });
  });
  it('has no GPU memory without a GPU', () => {
    expect(memoryOf({ ...machine, gpu_vendor: 'none' }, now).gpu).toBeNull();
  });
});

describe('gpuUse', () => {
  const machine = { gpu_vendor: 'nvidia', vram_gb: 15.5, unified_mem: false } as HardwareProfile;
  const using = (mb: number) => ({ gpu: { mem_total_mb: 16384, mem_used_mb: mb } }) as SysStats;
  const slots = [{ vram_est_gb: 5 }, { vram_est_gb: 1 }] as ModelSlot[];

  it('counts what other programs use', () => {
    expect(gpuUse(slots, machine, using(10240))).toEqual({ total: 16, models: 6, others: 4, free: 6 });
  });
  it('does not go below zero while a model loads', () => {
    expect(gpuUse(slots, machine, using(4096))).toEqual({ total: 16, models: 6, others: 0, free: 12 });
  });
  it('says nothing about other programs without live numbers', () => {
    expect(gpuUse(slots, machine, null)).toEqual({ total: 15.5, models: 6, others: null, free: 9.5 });
  });
  it('is nothing without a GPU', () => {
    expect(gpuUse(slots, { ...machine, gpu_vendor: 'none' }, null)).toBeNull();
    expect(gpuUse(slots, null, null)).toBeNull();
  });
});
