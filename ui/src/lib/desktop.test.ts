import type { Channel } from '@tauri-apps/api/core';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { registerPrompt, setKey } from './auth';
import { setDesktopEngine } from './connection';
import { checkKey, errorFrom, request } from './http';
import { events } from './sse';

interface Sent {
  request: { engine: string; method: string; path: string; headers: [string, string][]; body: string | null; key: string | null };
  chunks: Channel;
}

const HEAD = { status: 200, headers: [['content-type', 'text/event-stream']] };

let sent: Sent[];
let cancelled: number[];
let savedKeys: unknown[];
let answer: () => unknown;

/** Deliver to the page what the app sends through the channel of the last request. */
function deliver(message: string | { error: string | null }, index: number) {
  const { runCallback } = (window as any).__TAURI_INTERNALS__;
  const payload = typeof message === 'string' ? new TextEncoder().encode(message).buffer : message;
  runCallback(sent.at(-1)!.chunks.id, { message: payload, index });
}

beforeEach(() => {
  sent = [];
  cancelled = [];
  savedKeys = [];
  answer = () => HEAD;
  setDesktopEngine({ name: 'gpu box', address: 'http://gpu:11430', local: false });
  mockIPC((command, args) => {
    if (command === 'cancel_request') return void cancelled.push((args as { id: number }).id);
    if (command === 'save_key') return (savedKeys.push(args), { only_until_closed: null });
    expect(command).toBe('engine_request');
    sent.push(args as unknown as Sent);
    return answer();
  });
});
afterEach(clearMocks);

describe('a request in the desktop app', () => {
  it('goes to the app as a path with method, headers and body', async () => {
    await request('/lf/config', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: '{"a":1}',
    });
    expect(sent[0].request).toEqual({
      engine: 'http://gpu:11430',
      method: 'POST',
      path: '/lf/config',
      headers: [['content-type', 'application/json']],
      body: '{"a":1}',
      key: null,
    });
  });

  it('leaves the key to the app, except for one that is being tried', async () => {
    await setKey('s3cret');
    expect(savedKeys).toEqual([{ address: 'http://gpu:11430', key: 's3cret' }]);
    await request('/lf/status');
    await checkKey('another');
    expect(sent.map(({ request }) => request.key)).toEqual([null, 'another']);
  });

  it('asks for the key and repeats a refused change', async () => {
    const answers = [401, 200];
    answer = () => {
      deliver('{"error":{"message":"","code":"management_key_required"}}', 0);
      deliver({ error: null }, 1);
      return { status: answers.shift(), headers: [] };
    };
    const forget = registerPrompt(async () => (await setKey('s3cret'), true));
    expect((await request('/lf/config', { method: 'POST' })).status).toBe(200);
    forget();
  });

  it('streams the body in order, also when parts arrive out of order', async () => {
    const res = await request('/lf/status/stream');
    expect(res.headers.get('Content-Type')).toBe('text/event-stream');
    const received: string[] = [];
    const reading = (async () => {
      for await (const { data } of events(res.body!)) received.push(data);
    })();
    deliver('data: 1\n\nda', 0);
    deliver('data: 3\n\n', 2);
    deliver('ta: 2\n\n', 1);
    deliver({ error: null }, 3);
    await reading;
    expect(received).toEqual(['1', '2', '3']);
  });

  it('keeps what arrives before the answer itself', async () => {
    answer = () => (deliver('{"ok":', 0), deliver('true}', 1), deliver({ error: null }, 2), HEAD);
    expect(await (await request('/lf/config')).json()).toEqual({ ok: true });
  });

  it('passes a refusal on with its explanation', async () => {
    answer = () => {
      deliver('{"error":{"message":"Unknown host.","code":"host_not_allowed"}}', 0);
      deliver({ error: null }, 1);
      return { status: 403, headers: [] };
    };
    const error = await errorFrom(await request('/lf/status'));
    expect([error.status, error.code, error.message]).toEqual([403, 'host_not_allowed', 'Unknown host.']);
  });

  it('accepts an answer that may not have a body', async () => {
    answer = () => ({ status: 204, headers: [] });
    expect((await request('/lf/x', { method: 'DELETE' })).status).toBe(204);
  });

  it('fails like fetch when the engine cannot be reached', async () => {
    answer = () => Promise.reject('connection refused');
    await expect(request('/health')).rejects.toThrow(new TypeError('connection refused'));
  });

  it('fails in the middle when the connection is lost', async () => {
    const res = await request('/lf/logs/tail');
    deliver('half', 0);
    deliver({ error: 'connection reset' }, 1);
    await expect(res.text()).rejects.toThrow('connection reset');
  });

  it('is cancelled when it is aborted while streaming', async () => {
    const controller = new AbortController();
    const res = await request('/lf/logs/stream', { signal: controller.signal });
    const reading = res.text();
    controller.abort();
    await expect(reading).rejects.toMatchObject({ name: 'AbortError' });
    expect(cancelled).toEqual([sent[0].chunks.id]);
    deliver('late', 0); // ignored
  });

  it('is cancelled when it is aborted before the answer, even if the answer comes first', async () => {
    let respond = (_: unknown) => {};
    answer = () => new Promise((resolve) => (respond = resolve));
    const controller = new AbortController();
    const pending = request('/v1/chat/completions', { method: 'POST', signal: controller.signal });
    controller.abort();
    await expect(pending).rejects.toMatchObject({ name: 'AbortError' });
    respond(HEAD);
    await new Promise((resolve) => setTimeout(resolve));
    const { id } = sent[0].chunks;
    expect(cancelled).toEqual([id, id]);
  });

  it('is cancelled when the reader stops', async () => {
    const res = await request('/lf/logs/stream');
    await res.body!.cancel();
    expect(cancelled).toEqual([sent[0].chunks.id]);
  });

  it('is over once complete: a later abort does nothing', async () => {
    const controller = new AbortController();
    const res = await request('/lf/status', { signal: controller.signal });
    deliver({ error: null }, 0);
    await res.text();
    controller.abort();
    expect(cancelled).toEqual([]);
  });
});
