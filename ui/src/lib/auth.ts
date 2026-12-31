/**
 * The daemon's key and the one dialog that asks for it.
 *
 * In a browser the key lives in this module's memory only. Any script that ever
 * runs on the page can read web storage, and a key left there outlives the
 * visit; the price is that a reload asks again. In the desktop app the page does
 * not hold the key at all: it hands it over, and the app adds it to each request
 * (ADR-012).
 */

import { writable } from 'svelte/store';
import { baseUrl, isDesktop } from '#lib/connection.ts';
import { saveKey } from '#lib/connections.ts';
import { toast } from '#lib/stores/toasts.ts';

/**
 * What a refused request needs a key for. `use`: run models and read state;
 * every key does. `manage`: change the daemon or read its logs; that takes the
 * admin key if the daemon has one (ADR-014).
 */
export type KeyNeed = 'use' | 'manage';

let key: string | null = null;
let heldByApp = false;
let changes = 0;
let prompt: ((need: KeyNeed) => Promise<boolean>) | null = null;
let openPrompt: Promise<boolean> | null = null;
const listeners = new Set<() => void>();

/** Set once the daemon refused something that loads by itself. Shown as a banner. */
export const keyNeeded = writable<KeyNeed | null>(null);

/** The key a browser sends; always null in the desktop app. */
export const currentKey = (): string | null => key;

/** Whether requests carry a key. */
export const hasKey = (): boolean => heldByApp || Boolean(key);

/** A number that differs after another key was entered. */
export const keyChanges = (): number => changes;

/** Use `value` for every request from now on, and tell whoever waited for a key. */
export async function setKey(value: string): Promise<void> {
  if (isDesktop()) {
    const notStored = await saveKey(baseUrl(), value);
    if (notStored) {
      toast.warn(`The key is kept only until the app closes, because the key store of this computer did not take it: ${notStored}`, 10_000);
    }
    keyHeldByApp();
  } else {
    key = value;
    announce();
  }
}

/** The desktop app has a key for the engine in use. */
export function keyHeldByApp(): void {
  heldByApp = true;
  announce();
}

function announce(): void {
  changes += 1;
  keyNeeded.set(null);
  for (const listener of [...listeners]) listener();
}

/** Calls `listener` each time a key is entered. Returns the unsubscribe function. */
export function onKeyEntered(listener: () => void): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}

/** The key dialog registers itself here: it resolves to whether a key was entered. */
export function registerPrompt(ask: (need: KeyNeed) => Promise<boolean>): () => void {
  prompt = ask;
  return () => {
    if (prompt === ask) prompt = null;
  };
}

/** Ask the user for a key. Callers that ask while the dialog is open share its answer. */
export function askForKey(need: KeyNeed): Promise<boolean> {
  if (!prompt) return Promise.resolve(false);
  openPrompt ??= prompt(need).finally(() => (openPrompt = null));
  return openPrompt;
}
