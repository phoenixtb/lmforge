import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

export const KEY = 'e2e-key';
export const ADMIN_KEY = 'e2e-admin-key';

/**
 * A name for this machine that the browser resolves itself (see
 * playwright.config.ts). To the browser the page is then as insecure as one
 * opened from another machine: only `localhost` counts as secure over http.
 */
export const REMOTE_HOST = 'engine-box';

/** The engine of each daemon takes the next port. None is LMForge's own 11430. */
export const DAEMONS = {
  /** Default settings. */
  local: { url: 'http://localhost:11530', port: 11530, config: '' },
  /** To this one, the browser is another machine of the network. */
  remote: {
    url: `http://${REMOTE_HOST}:11540`,
    port: 11540,
    config: `api_key = "${KEY}"\nmanagement_networks = []\n`,
  },
  /** This one answers nobody without the key. */
  locked: {
    url: `http://${REMOTE_HOST}:11550`,
    port: 11550,
    config: `api_key = "${KEY}"\ntrusted_networks = []\n`,
  },
  /** Another machine of the network again, but there is no key to give. */
  keyless: {
    url: `http://${REMOTE_HOST}:11560`,
    port: 11560,
    config: 'management_networks = []\n',
  },
  /** This one answers nobody without a key, and has one for apps and one for the administrator. */
  scoped: {
    url: `http://${REMOTE_HOST}:11570`,
    port: 11570,
    config: `api_key = "${KEY}"\nadmin_key = "${ADMIN_KEY}"\ntrusted_networks = []\n`,
  },
} as const;

export type DaemonName = keyof typeof DAEMONS;

// Playwright loads this once per worker as well: all of them must agree on it.
const homes = (process.env.LMFORGE_E2E_HOME ??= mkdtempSync(join(tmpdir(), 'lmforge-ui-e2e-')));

export const configFile = (name: DaemonName) => join(homes, name, '.lmforge', 'config.toml');

/** Playwright `webServer` entry for a real daemon with a home directory of its own. */
export function server(name: DaemonName) {
  const { port, config } = DAEMONS[name];
  if (config && !process.env.TEST_WORKER_INDEX) {
    mkdirSync(join(homes, name, '.lmforge'), { recursive: true });
    writeFileSync(configFile(name), config);
  }
  const bin = resolve(process.env.LMFORGE_E2E_BIN ?? '../target/debug/lmforge');
  return {
    command: `"${bin}" init && exec "${bin}" start --foreground --port ${port}`,
    url: `http://127.0.0.1:${port}/health`,
    reuseExistingServer: false,
    timeout: 120_000,
    env: {
      HOME: join(homes, name),
      LMFORGE_LLAMACPP_VARIANT: 'cpu',
    },
  };
}
