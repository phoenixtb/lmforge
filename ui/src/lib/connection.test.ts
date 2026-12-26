import { afterEach, describe, expect, it, vi } from 'vitest';
import { baseUrl, engineAddress, isDesktop } from './connection';

const openedAt = (origin: string) => vi.stubGlobal('location', { origin });

afterEach(() => vi.unstubAllGlobals());

describe('baseUrl', () => {
  it('is the address the dashboard was opened at', () => {
    openedAt('http://192.168.1.20:11430');
    expect(baseUrl()).toBe('http://192.168.1.20:11430');
    expect(engineAddress()).toBe('192.168.1.20:11430');
    expect(isDesktop()).toBe(false);
  });

  it('is the local daemon in vite dev', () => {
    openedAt('http://localhost:1420');
    expect(baseUrl()).toBe('http://localhost:11430');
  });

  it('is the local daemon in the desktop app', () => {
    openedAt('tauri://localhost');
    vi.stubGlobal('__TAURI_INTERNALS__', {});
    expect(isDesktop()).toBe(true);
    expect(baseUrl()).toBe('http://localhost:11430');
  });
});
