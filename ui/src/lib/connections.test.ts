import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { get } from 'svelte/store';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { currentKey, hasKey, onKeyEntered, setKey } from './auth';
import { baseUrl, engineMachine, managesThisComputer } from './connection';
import { describeProbe, loadConnection, switchTo, type Probe } from './connections';
import { toasts } from './stores/toasts';

const LOCAL = 'http://127.0.0.1:11430';
const GPU = { name: 'gpu box', address: 'http://gpu:11430' };
const TUNNEL = { name: 'tunnel', address: 'http://127.0.0.1:9000' };

let active: { name: string; address: string };
let calls: [string, unknown][];
let keyStoreProblem: string | null;
const assign = vi.fn();

beforeEach(() => {
  active = GPU;
  calls = [];
  keyStoreProblem = null;
  assign.mockReset();
  toasts.set([]);
  vi.stubGlobal('location', { origin: 'tauri://localhost', assign });
  mockIPC((command, args) => {
    calls.push([command, args]);
    if (command === 'save_key') return { only_until_closed: keyStoreProblem };
    if (command === 'connections')
      return { local: LOCAL, active, all: [], has_key: false, problem: null };
  });
});
afterEach(() => {
  clearMocks();
  vi.unstubAllGlobals();
});

describe('the engine in use', () => {
  it('is known after loading, with its name', async () => {
    await loadConnection();
    expect([baseUrl(), engineMachine(), managesThisComputer()]).toEqual([GPU.address, GPU.name, false]);
  });

  it('can be started only if it is the one on this computer, not a tunnel', async () => {
    active = TUNNEL;
    await loadConnection();
    expect(managesThisComputer()).toBe(false);
    active = { name: 'This computer', address: LOCAL };
    await loadConnection();
    expect(managesThisComputer()).toBe(true);
  });

  it('is changed by loading the page again, without what the page remembered', async () => {
    sessionStorage.setItem('dismissed', 'x');
    await switchTo(GPU.address);
    expect(calls).toEqual([['use_connection', { address: GPU.address }]]);
    expect(assign).toHaveBeenCalledWith('/');
    expect(sessionStorage).toHaveLength(0);
  });
});

describe('a key entered in the desktop app', () => {
  it('goes to the app with its engine and does not stay in the page', async () => {
    await loadConnection();
    const entered = vi.fn();
    const stop = onKeyEntered(entered);
    await setKey('s3cret');
    stop();
    expect(calls.at(-1)).toEqual(['save_key', { address: GPU.address, key: 's3cret' }]);
    expect([currentKey(), hasKey(), entered.mock.calls.length]).toEqual([null, true, 1]);
    expect(get(toasts)).toEqual([]);
  });

  it('says so when it lasts only until the app closes', async () => {
    keyStoreProblem = 'no Secret Service';
    await setKey('s3cret');
    expect(get(toasts)[0].message).toMatch(/only until the app closes.*no Secret Service/);
  });
});

it('describes every test result, and only working ones as good', () => {
  const version = '0.3.1';
  const good: Probe[] = [
    { result: 'manages', version },
    { result: 'runs_models', version },
    { result: 'works_without_key', version },
  ];
  const bad: Probe[] = [
    { result: 'unreachable', reason: 'connection refused' },
    { result: 'certificate_refused', reason: 'UnknownIssuer', fingerprint: 'AB:CD' },
    { result: 'engine_behind_proxy_down' },
    { result: 'not_lmforge' },
    { result: 'host_not_allowed' },
    { result: 'key_needed' },
    { result: 'key_refused' },
    { result: 'unclear', status: 502 },
  ];
  expect(good.map((probe) => describeProbe(probe).ok)).toEqual([true, true, true]);
  expect(bad.some((probe) => describeProbe(probe).ok)).toBe(false);
  const texts = [...good, ...bad].map((probe) => describeProbe(probe).text);
  expect(new Set(texts).size).toBe(texts.length);
});

it('names the firewall when an engine that announces itself does not answer', () => {
  const text = (announced: boolean) => describeProbe({ result: 'unreachable', reason: 'timed out' }, '', announced).text;
  expect(text(true)).toContain('firewall');
  expect(text(true)).toContain('(timed out)');
  expect(text(false)).toContain('bind_address');
});

it('adds to a test result that the engine is of another version', () => {
  const text = (version: string) => describeProbe({ result: 'manages', version }, '0.3.1').text;
  expect(text('0.3.2')).not.toContain('this app');
  expect(text('0.4.0')).toContain('newer than this app (0.3.1)');
  expect(text('0.2.9')).toContain('older than this app (0.3.1)');
});
