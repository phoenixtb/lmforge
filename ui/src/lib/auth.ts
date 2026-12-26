/**
 * The daemon's API key and the one dialog that asks for it.
 *
 * The key lives in this module's memory only. Any script that ever runs on the
 * page can read web storage, and a key left there outlives the visit; the price
 * is that a reload asks again (ADR-012).
 */

import { writable } from 'svelte/store';

let key: string | null = null;
let prompt: (() => Promise<boolean>) | null = null;
let openPrompt: Promise<boolean> | null = null;
const listeners = new Set<() => void>();

/** True once the daemon refused something that loads by itself. Shown as a banner. */
export const keyNeeded = writable(false);

export const apiKey = (): string | null => key;

/** Use `value` for every request from now on, and tell whoever waited for a key. */
export function setKey(value: string): void {
  key = value;
  keyNeeded.set(false);
  for (const listener of [...listeners]) listener();
}

/** Calls `listener` each time a key is entered. Returns the unsubscribe function. */
export function onKeyEntered(listener: () => void): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}

/** The key dialog registers itself here: it resolves to whether a key was entered. */
export function registerPrompt(ask: () => Promise<boolean>): () => void {
  prompt = ask;
  return () => {
    if (prompt === ask) prompt = null;
  };
}

/** Ask the user for the key. Callers that ask while the dialog is open share its answer. */
export function askForKey(): Promise<boolean> {
  if (!prompt) return Promise.resolve(false);
  openPrompt ??= prompt().finally(() => (openPrompt = null));
  return openPrompt;
}
