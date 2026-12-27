import { defineConfig } from '@playwright/test';
import { DAEMONS, REMOTE_HOST, server } from './e2e/daemons';

export default defineConfig({
  testDir: 'e2e',
  workers: 1, // the daemons are shared, and some tests change their settings
  forbidOnly: !!process.env.CI,
  reporter: 'list',
  use: {
    baseURL: DAEMONS.local.url,
    trace: 'retain-on-failure',
    launchOptions: {
      executablePath: process.env.LMFORGE_E2E_CHROMIUM,
      args: [`--host-resolver-rules=MAP ${REMOTE_HOST} 127.0.0.1`],
    },
  },
  webServer: [server('local'), server('remote'), server('locked'), server('keyless'), server('scoped')],
});
