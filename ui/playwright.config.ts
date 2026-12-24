import { defineConfig } from '@playwright/test';
import { mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

// The tests run against a real daemon with a home directory of its own. The
// dashboard always calls localhost:11430, so the port is fixed; the run stops
// if something already listens there.
const daemon = resolve(process.env.LMFORGE_E2E_BIN ?? '../target/debug/lmforge');
// The config is loaded once per worker as well: all of them must agree on it.
const home = (process.env.LMFORGE_E2E_HOME ??= mkdtempSync(join(tmpdir(), 'lmforge-ui-e2e-')));

export default defineConfig({
  testDir: 'e2e',
  workers: 1, // one daemon, and one test changes its settings
  forbidOnly: !!process.env.CI,
  reporter: 'list',
  use: {
    baseURL: 'http://localhost:11430',
    trace: 'retain-on-failure',
    launchOptions: { executablePath: process.env.LMFORGE_E2E_CHROMIUM },
  },
  webServer: {
    command: `"${daemon}" init && exec "${daemon}" start --foreground`,
    url: 'http://localhost:11430/health',
    reuseExistingServer: false,
    timeout: 120_000,
    env: {
      HOME: home,
      LMFORGE_UI_DIR: resolve('build-web'),
      LMFORGE_LLAMACPP_VARIANT: 'cpu',
    },
  },
});
