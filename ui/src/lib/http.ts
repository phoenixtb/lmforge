/** Requests to the daemon: its address, the key, and what happens when it is refused. */

import { askForKey, currentKey, keyChanges, keyNeeded, type KeyNeed } from '#lib/auth.ts';
import { baseUrl, isDesktop } from '#lib/connection.ts';
import { engineFetch } from '#lib/desktop.ts';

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

/** Send a request with the key in use, or with one to try. */
function send(path: string, init: RequestInit, tried: string | null = null): Promise<Response> {
  if (isDesktop()) return engineFetch(path, init, tried);
  const key = tried ?? currentKey();
  const headers = new Headers(init.headers);
  if (key) headers.set('Authorization', `Bearer ${key}`);
  return fetch(`${baseUrl()}${path}`, { ...init, headers });
}

/** What another key would change about this refusal; null when none would, or it is no refusal. */
export async function keyNeededFor(res: Response): Promise<KeyNeed | null> {
  if (res.status !== 401 && res.status !== 403) return null;
  const code = (await errorFrom(res.clone())).code;
  if (code === 'management_key_required' || code === 'admin_key_required') return 'manage';
  return res.status === 401 ? 'use' : null;
}

/**
 * Fetch `path` from the daemon. When it is refused for lack of a key, it is
 * repeated after the user entered one. Repeating is safe for every method,
 * because the daemon refuses a request before it acts on it. It can happen
 * twice: a key good enough for reading may turn out not to be for managing.
 */
export async function request(
  path: string,
  init: RequestInit = {},
  { interactive = (init.method ?? 'GET') !== 'GET' }: RequestOptions = {},
): Promise<Response> {
  let met: KeyNeed | null = null;
  for (;;) {
    const sentWith = keyChanges();
    const res = await send(path, init);
    const need = await keyNeededFor(res);
    if (!need) return res;
    if (!interactive) {
      keyNeeded.set(need);
      return res;
    }
    if (met === need || met === 'manage') return res;
    met = need;
    // The key may have been entered while this request was under way.
    if (keyChanges() === sentWith && !(await askForKey(need))) return res;
  }
}

/** Turn a response that is not ok into an [`ApiError`]. */
export async function errorFrom(res: Response): Promise<ApiError> {
  const body = await res.json().catch(() => null);
  const error = body?.error;
  const message = typeof error === 'string' ? error : error?.message;
  return new ApiError(message ?? `HTTP ${res.status}`, res.status, error?.code ?? null, body);
}

/** What `key` is good for, tried on a read that needs the admin key; null when the daemon does not know it. */
export async function checkKey(key: string): Promise<KeyNeed | null> {
  const res = await send('/lf/logs/list', { cache: 'no-store' }, key);
  if (res.ok) return 'manage';
  if (res.status === 401) return null;
  const error = await errorFrom(res);
  if (error.code === 'admin_key_required') return 'use';
  throw error;
}

/** Which keys the daemon has; null when it does not tell this client. */
export async function configuredKeys(): Promise<{ api: boolean; admin: boolean } | null> {
  try {
    const res = await send('/lf/config', { cache: 'no-store' });
    if (!res.ok) return null;
    const config = await res.json();
    return { api: Boolean(config.api_key_set), admin: Boolean(config.admin_key_set) };
  } catch {
    return null;
  }
}
