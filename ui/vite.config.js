import adapter from "@sveltejs/adapter-static";
import { sveltekit } from "@sveltejs/kit/vite";
import { defineConfig } from "vite";

// @ts-expect-error process is a nodejs global
const env = process.env;
const host = env.TAURI_DEV_HOST;

// The desktop app loads the bundle from the root of its own origin; the daemon
// serves it under /ui. A single-page bundle holds absolute URLs, so each needs
// its own build. `npm run build:web` sets this variable.
const web = env.LMFORGE_UI_TARGET === "web";

// What the dashboard may load and run. SvelteKit writes it into index.html,
// because it alone knows the hash of the inline script that starts the page; the
// daemon adds the parts a <meta> policy cannot express (src/server/dashboard.rs).
/** @type {import('@sveltejs/kit/vite').Config['csp']} */
const dashboardPolicy = {
  mode: "hash",
  directives: {
    "default-src": ["self"],
    "script-src": ["self"],
    // Style attributes: app.html and Svelte's `style:` directives.
    "style-src": ["self", "unsafe-inline"],
    // The playground shows images the user gives by URL.
    "img-src": ["self", "data:", "blob:", "https:", "http:"],
    // Model search and download sizes come from Hugging Face.
    "connect-src": ["self", "https://huggingface.co"],
    "object-src": ["none"],
    "base-uri": ["none"],
  },
};

// https://vite.dev/config/
export default defineConfig({
  plugins: [
    sveltekit({
      // Neither the app nor the daemon renders pages on a server: the bundle is a
      // single page (https://svelte.dev/docs/kit/single-page-apps).
      adapter: adapter({
        pages: web ? "build-web" : "build",
        fallback: "index.html",
      }),
      paths: { base: web ? "/ui" : "" },
      csp: web ? dashboardPolicy : undefined,
    }),
  ],

  // Vite options tailored for Tauri development and only applied in `tauri dev` or `tauri build`
  //
  // 1. prevent Vite from obscuring rust errors
  clearScreen: false,
  // 2. tauri expects a fixed port, fail if that port is not available
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 1421,
        }
      : undefined,
    watch: {
      // 3. tell Vite to ignore watching `src-tauri`
      ignored: ["**/src-tauri/**"],
    },
  },
});
