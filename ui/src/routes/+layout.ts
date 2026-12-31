// Tauri doesn't have a Node.js server to do proper SSR
// so we use adapter-static with a fallback to index.html to put the site in SPA mode
// See: https://svelte.dev/docs/kit/single-page-apps
// See: https://v2.tauri.app/start/frontend/sveltekit/ for more info
import { isDesktop } from '#lib/connection.ts';
import { loadConnection } from '#lib/connections.ts';

export const ssr = false;

/** Every page may ask for the engine's address, so it is known before the first one is shown. */
export async function load() {
  return { connections: isDesktop() ? await loadConnection() : null };
}
