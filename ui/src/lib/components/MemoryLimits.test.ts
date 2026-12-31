import { render, screen } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { beforeEach, expect, it, vi } from 'vitest';
import * as api from '#lib/api.ts';
import MemoryLimits from './MemoryLimits.svelte';

vi.mock('#lib/api.ts');
vi.mock('#lib/connection.ts', () => ({ managesThisComputer: () => thisComputer, engineMachine: () => 'gpu box' }));

let thisComputer: boolean;
const onsaved = vi.fn();
const onrestart = vi.fn();
const user = userEvent.setup();
const config = { port: 11430, resources: { max_gpu_memory_gb: null, max_system_memory_gb: null, request_queue_size: 32 } };

const show = (props = {}) =>
  render(MemoryLimits, { config, engineId: 'llamacpp', restartNeeded: false, restarting: false, onsaved, onrestart, ...props });
const gpu = () => screen.findByLabelText('GPU memory limit');
const save = () => screen.getByRole('button', { name: 'Save' });

beforeEach(() => {
  vi.resetAllMocks();
  thisComputer = true;
  vi.mocked(api.getConfig).mockResolvedValue(config);
  vi.mocked(api.postConfig).mockResolvedValue({ status: 'updated', restart_required: true });
  vi.mocked(api.getSysInfo).mockRejectedValue(new Error('no numbers'));
  vi.mocked(api.getHardware).mockResolvedValue({ gpu_vendor: 'nvidia', vram_gb: 16, total_ram_gb: 24, unified_mem: false } as api.HardwareProfile);
});

it('saves a limit and passes on that it waits for a restart', async () => {
  show();
  expect(save()).toBeDisabled();
  await user.type(await gpu(), '11');
  await user.click(save());
  const saved = { port: 11430, resources: { max_gpu_memory_gb: 11, max_system_memory_gb: null, request_queue_size: 32 } };
  expect(api.postConfig).toHaveBeenCalledWith(saved);
  expect(onsaved).toHaveBeenCalledWith(saved, true);
});

it('removes a limit when the field is empty', async () => {
  show({ config: { resources: { max_gpu_memory_gb: 8 } } });
  await user.clear(await gpu());
  await user.click(save());
  expect(vi.mocked(api.postConfig).mock.calls[0][0].resources).toMatchObject({ max_gpu_memory_gb: null });
});

it('asks for a restart when a version 0.3.1 engine does not', async () => {
  vi.mocked(api.postConfig).mockResolvedValue({ status: 'updated', restart_required: false });
  show();
  await user.type(await gpu(), '11');
  await user.click(save());
  expect(onsaved).toHaveBeenLastCalledWith(expect.anything(), true);
});

it('does not save what is not a limit', async () => {
  show();
  await user.type(await gpu(), '0');
  expect(save()).toBeDisabled();
  expect(screen.getByText(/Enter a number above 0/)).toBeInTheDocument();
});

it('says when a limit is larger than the memory', async () => {
  show();
  await screen.findByText('16.0 GB installed.');
  await user.type(await gpu(), '20');
  expect(screen.getByText(/limit changes nothing/)).toBeInTheDocument();
});

it('says what a limit leaves for other programs', async () => {
  show();
  await screen.findByText('16.0 GB installed.');
  await user.type(await gpu(), '11.5');
  expect(screen.getByText('Leaves at least 4.5 GB for other programs.')).toBeInTheDocument();
});

it('does not say so for the one memory of a Mac', async () => {
  vi.mocked(api.getHardware).mockResolvedValue({ gpu_vendor: 'apple', vram_gb: 18, total_ram_gb: 24, unified_mem: true } as api.HardwareProfile);
  show();
  await screen.findByText('18.0 GB installed.');
  await user.type(await gpu(), '10');
  expect(screen.queryByText(/for other programs\.$/, { selector: '.note' })).toBeNull();
});

it('has no GPU field without a GPU', async () => {
  vi.mocked(api.getHardware).mockResolvedValue({ gpu_vendor: 'none', vram_gb: 0, total_ram_gb: 8, unified_mem: false } as api.HardwareProfile);
  show();
  await screen.findByText('8.0 GB installed.');
  expect(screen.queryByLabelText('GPU memory limit')).toBeNull();
});

it('is off for an engine that ignores limits, and says why', async () => {
  show({ engineId: 'omlx' });
  expect(await gpu()).toBeDisabled();
  expect(screen.getByText(/work with llama.cpp only/)).toBeInTheDocument();
});

it('restarts the engine of this computer, and names the command for another one', async () => {
  const { unmount } = show({ restartNeeded: true });
  await user.click(screen.getByRole('button', { name: 'Restart' }));
  expect(onrestart).toHaveBeenCalled();
  unmount();
  thisComputer = false;
  show({ restartNeeded: true });
  expect(screen.queryByRole('button', { name: 'Restart' })).toBeNull();
  expect(screen.getByText('lmforge service restart')).toBeInTheDocument();
});
