import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { setKey } from './auth';
import { follow, SseParser, type SseMessage } from './sse';

describe('SseParser', () => {
  const parse = (...chunks: string[]) => {
    const parser = new SseParser();
    return chunks.flatMap((chunk) => parser.push(chunk));
  };

  it('puts events back together wherever the chunks end', () => {
    const text = 'event: ping\r\ndata: {}\r\n\r\ndata: a\ndata: b\n\n';
    const expected = [
      { event: 'ping', data: '{}' },
      { event: 'message', data: 'a\nb' },
    ];
    expect(parse(text)).toEqual(expected);
    expect(parse(...text)).toEqual(expected);
  });

  it('skips comments, unknown fields and events without data', () => {
    expect(parse(': keep-alive\n\nid: 7\nevent: x\n\ndata:no space\n\n')).toEqual([
      { event: 'message', data: 'no space' },
    ]);
  });

  it('keeps an unfinished event to itself', () => {
    expect(parse('data: a\n')).toEqual([]);
  });

  it('reads the reconnect delay', () => {
    const parser = new SseParser();
    parser.push('retry: 2500\nretry: soon\n\n');
    expect(parser.retry).toBe(2500);
  });
});

describe('follow', () => {
  const encoder = new TextEncoder();
  let streams: ReadableStreamDefaultController<Uint8Array>[];
  let messages: SseMessage[];
  let close = () => {};

  const connect = async (signal: AbortSignal) => {
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        streams.push(controller);
        signal.addEventListener('abort', () => controller.error(new Error('aborted')));
      },
    });
    return new Response(body);
  };
  const open = vi.fn(connect);
  const send = (text: string) => streams.at(-1)!.enqueue(encoder.encode(text));
  const advance = (ms: number) => vi.advanceTimersByTimeAsync(ms);
  /** `random() = 1`: the full delay, so that the times below are exact. */
  const start = () => {
    close = follow(open, (message) => messages.push(message), () => 1);
    return advance(0);
  };

  beforeEach(() => {
    vi.useFakeTimers();
    open.mockReset().mockImplementation(connect);
    streams = [];
    messages = [];
  });
  afterEach(() => {
    close();
    vi.useRealTimers();
  });

  it('delivers messages and reconnects when the stream ends', async () => {
    await start();
    send('data: 1\n\n');
    await advance(0);
    expect(messages).toEqual([{ event: 'message', data: '1' }]);
    streams[0].close();
    await advance(999);
    expect(open).toHaveBeenCalledTimes(1);
    await advance(1);
    expect(open).toHaveBeenCalledTimes(2);
  });

  it('waits longer after each failure, up to 30 s', async () => {
    open.mockRejectedValue(new TypeError('unreachable'));
    await start();
    for (const delay of [1000, 2000, 4000, 8000, 16000, 30000, 30000]) {
      const before = open.mock.calls.length;
      await advance(delay - 1);
      expect(open).toHaveBeenCalledTimes(before);
      await advance(1);
      expect(open).toHaveBeenCalledTimes(before + 1);
    }
  });

  it('reconnects a silent stream, and a ping counts as a sign of life', async () => {
    await start();
    await advance(40_000);
    send('event: ping\ndata: {}\n\n');
    await advance(40_000);
    expect(open).toHaveBeenCalledTimes(1);
    await advance(5_000 + 1_000);
    expect(open).toHaveBeenCalledTimes(2);
  });

  it('stops after a refusal until a key is entered', async () => {
    open.mockResolvedValueOnce(new Response(null, { status: 401 }));
    await start();
    await advance(120_000);
    expect(open).toHaveBeenCalledTimes(1);
    setKey('s3cret');
    await advance(0);
    expect(open).toHaveBeenCalledTimes(2);
  });

  it('does nothing more once closed', async () => {
    await start();
    close();
    await advance(120_000);
    expect(open).toHaveBeenCalledTimes(1);
    expect(open.mock.calls[0][0].aborted).toBe(true);
  });
});
