/** Requests to the daemon: its address, the API key, and what happens when it is refused. */

import { apiKey, askForKey, keyNeeded } from '$lib/auth';
import { baseUrl } from '$lib/connection';

/** A refused or failed request, with the daemon's own explanation as the message. */
export class ApiError extends Error {
  constructor(
    message: string,
    readonly status: number,
    /** Stable code from the error body, e.g. `management_key_required`. */
    readonly code: string | null,
    readonly body: unknown,
  ) {
    super(message);
  }
}

export interface RequestOptions {
  /**
   * Whether the user is waiting for this request, so that a refusal may open the
   * key dialog. Requests that run on load or on a timer must not: they would
   * reopen a dialog the user has just closed. Default: everything but GET.
   */
  interactive?: boolean;
}

function send(path: string, init: RequestInit, key: string | null): Promise<Response> {
  const headers = new Headers(init.headers);
  if (key) headers.set('Authorization', `Bearer ${key}`);
  return fetch(`${baseUrl()}${path}`, { ...init, headers });
}

/**
 * Fetch `path` from the daemon. A 401 is retried once after the user entered a
 * key; that is safe for every method, because the daemon refuses a request
 * before it acts on it.
 */
export async function request(
  path: string,
  init: RequestInit = {},
  { interactive = (init.method ?? 'GET') !== 'GET' }: RequestOptions = {},
): Promise<Response> {
  const sentKey = apiKey();
  const res = await send(path, init, sentKey);
  if (res.status !== 401) return res;
  if (!interactive) {
    keyNeeded.set(true);
    return res;
  }
  // The key may have been entered while this request was under way.
  if (apiKey() === sentKey && !(await askForKey())) return res;
  return send(path, init, apiKey());
}

/** Turn a response that is not ok into an [`ApiError`]. */
export async function errorFrom(res: Response): Promise<ApiError> {
  const body = await res.json().catch(() => null);
  const error = body?.error;
  const message = typeof error === 'string' ? error : error?.message;
  return new ApiError(message ?? `HTTP ${res.status}`, res.status, error?.code ?? null, body);
}

/** Whether the daemon accepts `key`, tried on a read that needs one. */
export async function isKeyAccepted(key: string): Promise<boolean> {
  const res = await send('/lf/logs/list', { cache: 'no-store' }, key);
  if (res.status !== 401 && !res.ok) throw await errorFrom(res);
  return res.ok;
}

/** Whether the daemon has a key at all; null when it does not tell this client. */
export async function hasKeyConfigured(): Promise<boolean | null> {
  try {
    const res = await send('/lf/config', { cache: 'no-store' }, null);
    return res.ok ? Boolean((await res.json()).api_key_set) : null;
  } catch {
    return null;
  }
}
