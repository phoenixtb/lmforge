/**
 * Server-sent events over `fetch`. The browser's `EventSource` cannot send an
 * `Authorization` header, and a key does not belong in a URL.
 */

import { onKeyEntered } from '#lib/auth.ts';

export interface SseMessage {
  event: string;
  data: string;
}

/** Splits a text stream into events. Chunks may end anywhere, also inside a line. */
export class SseParser {
  /** Reconnect delay the server asked for, in ms. */
  retry: number | null = null;
  private buffer = '';
  private event = '';
  private data: string[] = [];

  push(chunk: string): SseMessage[] {
    this.buffer += chunk;
    // A CR at the very end may be the first half of a CRLF.
    const held = this.buffer.endsWith('\r') ? '\r' : '';
    const lines = this.buffer.slice(0, this.buffer.length - held.length).split(/\r\n|\r|\n/);
    this.buffer = (lines.pop() ?? '') + held;
    return lines.flatMap((line) => this.line(line) ?? []);
  }

  private line(line: string): SseMessage | null {
    if (line === '') {
      const message = { event: this.event || 'message', data: this.data.join('\n') };
      const empty = this.data.length === 0;
      this.event = '';
      this.data = [];
      return empty ? null : message;
    }
    const colon = line.indexOf(':');
    if (colon === 0) return null; // comment
    const field = colon < 0 ? line : line.slice(0, colon);
    const value = colon < 0 ? '' : line.slice(colon + 1).replace(/^ /, '');
    if (field === 'data') this.data.push(value);
    else if (field === 'event') this.event = value;
    else if (field === 'retry' && /^\d+$/.test(value)) this.retry = Number(value);
    return null;
  }
}

/**
 * The events until the stream ends or its request is aborted. Leaving the loop
 * early closes the connection.
 */
export async function* events(
  body: ReadableStream<Uint8Array>,
  parser = new SseParser(),
): AsyncGenerator<SseMessage, void, void> {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return;
      yield* parser.push(decoder.decode(value, { stream: true }));
    }
  } finally {
    reader.cancel().catch(() => {}); // rejects when the stream has failed already
  }
}

const MIN_DELAY_MS = 1_000;
const MAX_DELAY_MS = 30_000;
/** The daemon sends a ping every 15 s; three missed ones mean the connection is dead. */
const SILENCE_MS = 45_000;

/**
 * Keep an event stream open: reconnect when it ends, fails or goes silent, with
 * growing delays. After a 401 it waits for a key instead of asking again and
 * again. Returns the function that closes it.
 */
export function follow(
  open: (signal: AbortSignal) => Promise<Response>,
  onMessage: (message: SseMessage) => void,
  random: () => number = Math.random,
): () => void {
  let closed = false;
  let failures = 0;
  let connection: AbortController | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let stopWaiting = () => {};
  const parserRetry = { ms: MIN_DELAY_MS };

  async function connect(): Promise<void> {
    stopWaiting();
    const controller = (connection = new AbortController());
    const watchdog = () => {
      clearTimeout(timer);
      timer = setTimeout(() => controller.abort(), SILENCE_MS);
    };
    watchdog();
    let refused = false;
    try {
      const res = await open(controller.signal);
      refused = res.status === 401;
      if (res.ok && res.body) {
        const parser = new SseParser();
        for await (const message of events(res.body, parser)) {
          failures = 0;
          parserRetry.ms = parser.retry ?? parserRetry.ms;
          watchdog();
          if (!closed) onMessage(message);
        }
      }
    } catch {
      // Unreachable, broken off or aborted by the watchdog: reconnect below.
    }
    clearTimeout(timer);
    if (closed) return;
    if (refused) {
      stopWaiting = onKeyEntered(() => void connect());
      return;
    }
    const delay = Math.min(parserRetry.ms * 2 ** failures, MAX_DELAY_MS);
    failures += 1;
    // Between half and all of the delay, so that open pages do not return in step.
    timer = setTimeout(() => void connect(), delay * (0.5 + random() / 2));
  }

  void connect();
  return () => {
    closed = true;
    clearTimeout(timer);
    stopWaiting();
    connection?.abort();
  };
}
