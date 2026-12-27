import { get } from 'svelte/store';
import { beforeEach, describe, expect, it, vi } from 'vitest';

type Auth = typeof import('./auth');
type Http = typeof import('./http');

const KEY = 's3cret';
const fetchMock = vi.fn<typeof fetch>();
let auth: Auth;
let http: Http;

/** Requests as `METHOD path key`. */
const sent = () =>
  fetchMock.mock.calls.map(([url, init]) => {
    const authorization = new Headers(init?.headers).get('Authorization');
    return `${init?.method ?? 'GET'} ${String(url)} ${authorization}`;
  });

const refusal = (code = 'management_key_required', status = 401) =>
  Response.json({ error: { message: 'Needs the API key.', type: 'unauthorized', code } }, { status });

/** A daemon that wants the key for everything. */
function lockedDaemon() {
  fetchMock.mockImplementation(async (_url, init) =>
    new Headers(init?.headers).get('Authorization') === `Bearer ${KEY}` ? Response.json({}) : refusal(),
  );
}

beforeEach(async () => {
  // Each test starts like a freshly loaded page: without a key.
  vi.resetModules();
  auth = await import('./auth');
  http = await import('./http');
  fetchMock.mockReset();
  vi.stubGlobal('fetch', fetchMock);
  vi.stubGlobal('location', { origin: 'http://engine:11430' });
});

describe('request', () => {
  it('sends the key only when there is one', async () => {
    fetchMock.mockImplementation(async () => Response.json({}));
    await http.request('/lf/status');
    auth.setKey(KEY);
    await http.request('/lf/status');
    expect(sent()).toEqual([
      'GET http://engine:11430/lf/status null',
      `GET http://engine:11430/lf/status Bearer ${KEY}`,
    ]);
  });

  it('asks for the key and repeats a refused change once', async () => {
    lockedDaemon();
    const ask = vi.fn(async () => (auth.setKey(KEY), true));
    auth.registerPrompt(ask);
    const res = await http.request('/lf/config', { method: 'POST', body: '{}' });
    expect(res.ok).toBe(true);
    expect(ask).toHaveBeenCalledTimes(1);
    expect(sent()).toEqual([
      'POST http://engine:11430/lf/config null',
      `POST http://engine:11430/lf/config Bearer ${KEY}`,
    ]);
  });

  it('does not repeat a second time', async () => {
    fetchMock.mockImplementation(async () => refusal());
    auth.registerPrompt(async () => (auth.setKey('wrong'), true));
    expect((await http.request('/lf/config', { method: 'POST' })).status).toBe(401);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it('asks again when the first key may read but not manage', async () => {
    fetchMock.mockImplementation(async (_url, init) => {
      const key = new Headers(init?.headers).get('Authorization');
      if (key === 'Bearer admin') return Response.json({});
      return key === 'Bearer api' ? refusal('admin_key_required', 403) : refusal('missing_or_invalid_api_key');
    });
    const ask = vi.fn(async (need: string) => (auth.setKey(need === 'use' ? 'api' : 'admin'), true));
    auth.registerPrompt(ask);
    expect((await http.request('/lf/config', { method: 'POST' })).ok).toBe(true);
    expect(ask.mock.calls).toEqual([['use'], ['manage']]);
  });

  it('does not ask for a key when no key would help', async () => {
    fetchMock.mockImplementation(async () => refusal('loopback_only', 403));
    const ask = vi.fn(async () => true);
    auth.registerPrompt(ask);
    expect((await http.request('/lf/shutdown', { method: 'POST' })).status).toBe(403);
    expect(ask).not.toHaveBeenCalled();
  });

  it('opens one dialog for changes refused at the same time', async () => {
    lockedDaemon();
    let enter = () => {};
    const ask = vi.fn(
      () =>
        new Promise<boolean>((resolve) => {
          enter = () => (auth.setKey(KEY), resolve(true));
        }),
    );
    auth.registerPrompt(ask);
    const both = [
      http.request('/lf/model/unload', { method: 'POST' }),
      http.request('/lf/errors/dismiss', { method: 'POST' }),
    ];
    await vi.waitFor(() => expect(ask).toHaveBeenCalled());
    enter();
    expect((await Promise.all(both)).map((r) => r.ok)).toEqual([true, true]);
    expect(ask).toHaveBeenCalledTimes(1);
  });

  it('returns the refusal when the dialog is cancelled', async () => {
    lockedDaemon();
    auth.registerPrompt(async () => false);
    const res = await http.request('/lf/config', { method: 'POST' });
    const error = await http.errorFrom(res);
    expect([error.message, error.status, error.code]).toEqual([
      'Needs the API key.',
      401,
      'management_key_required',
    ]);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('raises the banner instead of a dialog for a read that runs by itself', async () => {
    lockedDaemon();
    const ask = vi.fn(async () => true);
    auth.registerPrompt(ask);
    await http.request('/lf/sysinfo');
    expect(ask).not.toHaveBeenCalled();
    expect(get(auth.keyNeeded)).toBe('manage');
    auth.setKey(KEY);
    expect(get(auth.keyNeeded)).toBe(null);
  });
});

describe('errorFrom', () => {
  it('uses the explanation of the daemon, in either form', async () => {
    const message = async (body: unknown) =>
      (await http.errorFrom(Response.json(body, { status: 403 }))).message;
    expect(await message({ error: { message: 'Unknown host.', code: 'host_not_allowed' } })).toBe('Unknown host.');
    expect(await message({ error: 'would lose models' })).toBe('would lose models');
    expect((await http.errorFrom(new Response('oops', { status: 502 }))).message).toBe('HTTP 502');
  });
});

describe('the key', () => {
  it('never goes to Hugging Face', async () => {
    fetchMock.mockImplementation(async () => Response.json({ siblings: [] }));
    auth.setKey(KEY);
    const { fetchHfSizesBatch } = await import('./api');
    await fetchHfSizesBatch([{ key: 'm', repo: 'org/model', format: 'gguf' }]);
    expect(sent()).toEqual(['GET https://huggingface.co/api/models/org/model?blobs=true null']);
  });

  it('is never written to web storage', async () => {
    const setItem = vi.spyOn(Storage.prototype, 'setItem');
    auth.setKey(KEY);
    expect(setItem).not.toHaveBeenCalled();
    setItem.mockRestore();
  });
});
