import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { render, screen } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { getHealth } from '#lib/api.ts';
import { setDesktopEngine } from '#lib/connection.ts';
import { daemonOnline } from '#lib/stores/status.ts';
import VersionBanner from './VersionBanner.svelte';

vi.mock('#lib/api.ts', () => ({ getHealth: vi.fn() }));
const engineIs = (version: string) => vi.mocked(getHealth).mockResolvedValue({ status: 'ok', version });

beforeEach(() => {
  daemonOnline.set(true);
  setDesktopEngine({ name: 'gpu box', address: 'http://gpu:11430', local: false });
  mockIPC((command) => (command === 'plugin:app|version' ? '0.3.1' : null));
});
afterEach(() => {
  clearMocks();
  daemonOnline.set(null);
});

it('stays away when the versions fit', async () => {
  engineIs('0.3.4');
  render(VersionBanner);
  await vi.waitFor(() => expect(getHealth).toHaveBeenCalled());
  await new Promise((done) => setTimeout(done));
  expect(screen.queryByRole('status')).not.toBeInTheDocument();
});

it('warns, can be dismissed, and comes back when the engine changed', async () => {
  engineIs('0.4.0');
  render(VersionBanner);
  expect(await screen.findByRole('status')).toHaveTextContent('older than the engine on gpu box (0.4.0)');
  await userEvent.click(screen.getByRole('button', { name: 'Dismiss' }));
  expect(screen.queryByRole('status')).not.toBeInTheDocument();

  daemonOnline.set(false);
  await new Promise((done) => setTimeout(done));
  engineIs('0.5.0');
  daemonOnline.set(true);
  expect(await screen.findByRole('status')).toHaveTextContent('0.5.0');
});
