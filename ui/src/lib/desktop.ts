/**
 * `fetch` for the desktop app. The app's Rust side sends the request
 * (`ui/src-tauri/src/engine_client.rs`): it knows the engine's address and adds
 * the key (ADR-012).
 */

import { Channel, invoke } from '@tauri-apps/api/core';

interface ResponseHead {
  status: number;
  headers: [string, string][];
}

/** Part of the body, or what ends it. */
type Message = ArrayBuffer | { error: string | null };

/** Statuses a `Response` accepts only without a body. */
const NO_BODY = [204, 205, 304];

/** Like `fetch`: resolves when the engine has answered, with a body that streams. */
export async function engineFetch(
  path: string,
  init: RequestInit,
  key: string | null,
): Promise<Response> {
  const { signal } = init;
  signal?.throwIfAborted();

  const chunks = new Channel<Message>();
  const cancel = () => void invoke('cancel_request', { id: chunks.id });
  let open = true;
  let controller!: ReadableStreamDefaultController<Uint8Array>;
  const body = new ReadableStream<Uint8Array>({
    start: (c) => void (controller = c),
    cancel: () => {
      open = false;
      cancel();
    },
  });
  chunks.onmessage = (message) => {
    if (!open) return;
    if (!('error' in message)) {
      controller.enqueue(new Uint8Array(message));
      return;
    }
    open = false;
    if (message.error === null) controller.close();
    else controller.error(new TypeError(message.error));
  };

  const answer = invoke<ResponseHead>('engine_request', {
    request: {
      method: init.method ?? 'GET',
      path,
      headers: [...new Headers(init.headers)],
      body: init.body ?? null,
      key,
    },
    chunks,
  });
  const aborted = new Promise<never>((_, reject) => {
    signal?.addEventListener('abort', () => {
      if (!open) return;
      open = false;
      cancel();
      controller.error(signal.reason);
      reject(signal.reason);
    });
  });
  // Nobody waits for it once the engine has answered.
  aborted.catch(() => {});
  // The two commands may overtake each other: cancel again what has started after all.
  answer.then(() => signal?.aborted && cancel(), () => {});

  const failed = (cause: unknown): never => {
    throw new TypeError(String(cause)); // what fetch throws when there is no answer
  };
  const { status, headers } = await Promise.race([answer.catch(failed), aborted]);
  return new Response(NO_BODY.includes(status) ? null : body, { status, headers });
}

/** Give the app's own status poll the key. */
export const shareKey = (key: string | null): Promise<void> => invoke('set_engine_key', { key });
