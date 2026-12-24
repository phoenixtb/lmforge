// Tauri doesn't have a Node.js server to do proper SSR
// so we use adapter-static with a fallback to index.html to put the site in SPA mode
// See: https://svelte.dev/docs/kit/single-page-apps
// See: https://v2.tauri.app/start/frontend/sveltekit/ for more info
import adapter from "@sveltejs/adapter-static";
import { vitePreprocess } from "@sveltejs/vite-plugin-svelte";

// The desktop app loads the bundle from the root of its own origin; the daemon
// serves it under /ui. A single-page bundle holds absolute URLs, so each needs
// its own build. `npm run build:web` sets this variable.
const web = process.env.LMFORGE_UI_TARGET === "web";

/** @type {import('@sveltejs/kit').Config} */
const config = {
  preprocess: vitePreprocess(),
  kit: {
    adapter: adapter({
      pages: web ? "build-web" : "build",
      fallback: "index.html",
    }),
    paths: { base: web ? "/ui" : "" },
  },
};

export default config;
