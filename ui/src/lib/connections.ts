/** The desktop app's list of engines (`ui/src-tauri/src/connection_commands.rs`). */

import { invoke } from '@tauri-apps/api/core';
import { setDesktopEngine } from '#lib/connection.ts';
import { versionMismatch } from '#lib/version.ts';

export interface Connection {
  name: string;
  address: string;
  /** Fingerprint of the only certificate to accept, if the engine made it itself. */
  certificate?: string | null;
}

export interface Overview {
  /** Address of the engine on this computer. It is always in the list. */
  local: string;
  active: Connection;
  all: Connection[];
  has_key: boolean;
  /** Something is wrong with the saved list. */
  problem: string | null;
}

/** What an address and a key are good for. */
export type Probe =
  | { result: 'unreachable' | 'no_certificate_for_name'; reason: string }
  | { result: 'certificate_refused'; reason: string; fingerprint: string | null }
  | { result: 'engine_behind_proxy_down' }
  | { result: 'not_lmforge' | 'host_not_allowed' | 'key_needed' | 'key_refused' }
  | { result: 'works_without_key' | 'runs_models' | 'manages'; version: string }
  | { result: 'unclear'; status: number };

export const listConnections = (): Promise<Overview> => invoke('connections');

/** Learn which engine is in use. Before the first page is shown. */
export async function loadConnection(): Promise<Overview> {
  const overview = await listConnections();
  setDesktopEngine({ ...overview.active, local: overview.active.address === overview.local });
  return overview;
}

/** Add a connection, or change the one at `previous`. Resolves to what was saved. */
export const saveConnection = (
  connection: Connection,
  previous: string | null = null,
): Promise<Connection> => invoke('save_connection', { previous, ...connection });

export const removeConnection = (address: string): Promise<void> =>
  invoke('remove_connection', { address });

/** Try an address. Without a key, the one saved for this address is used. */
export const testConnection = (
  { address, certificate = null }: Pick<Connection, 'address' | 'certificate'>,
  key: string | null,
): Promise<Probe> => invoke('test_connection', { address, key, certificate });

/** Engines that announce themselves on the network. Takes a few seconds. */
export const findEngines = (): Promise<Connection[]> => invoke('find_engines');

/** Hand a key over. Resolves to why it lasts only until the app closes, or null if it is stored. */
export async function saveKey(address: string, key: string): Promise<string | null> {
  const saved = await invoke<{ only_until_closed: string | null }>('save_key', { address, key });
  return saved.only_until_closed;
}

/** Use another engine. Loads the app's page again, so that nothing of the old one is left on it. */
export async function switchTo(address: string): Promise<void> {
  await invoke('use_connection', { address });
  startOver();
}

export function startOver(): void {
  sessionStorage.clear(); // dismissed errors of the old engine
  window.location.assign('/');
}

/**
 * What to tell the user. `appVersion` adds a hint when the engine is of another version.
 * `announced`: the address came from a search, so an engine is there and open to the network.
 */
export function describeProbe(probe: Probe, appVersion = '', announced = false): { ok: boolean; text: string; fingerprint?: string | null } {
  const mismatch = 'version' in probe && versionMismatch(appVersion, probe.version);
  const hint = mismatch
    ? ` It is ${mismatch === 'engine_older' ? 'older' : 'newer'} than this app (${appVersion}); update the older one if something does not work.`
    : '';
  const works = (text: string) => ({ ok: true, text: text + hint });
  const fails = (text: string) => ({ ok: false, text });
  switch (probe.result) {
    case 'manages':
      return works(`Works. LMForge ${probe.version}; you can run models and manage the engine.`);
    case 'runs_models':
      return works(`Works. LMForge ${probe.version}; this key runs models, but managing the engine takes its admin key.`);
    case 'works_without_key':
      return works(`Works. LMForge ${probe.version}; you can run models without a key, but managing the engine takes one.`);
    case 'key_needed':
      return fails('The engine is there, but it needs a key: api_key or admin_key in config.toml on its machine.');
    case 'key_refused':
      return fails('The engine is there, but it did not accept the key.');
    case 'host_not_allowed':
      return fails('The engine does not know this host name. Use its IP address, enter a key, or add the name to allowed_hosts in its config.toml.');
    case 'not_lmforge':
      return fails('Something answers at this address, but it is not an LMForge engine.');
    case 'certificate_refused':
      return {
        ...fails(`Something answers at this address, but this computer does not trust its certificate. If a proxy answers, check the name in the address, or install the certificate authority of the proxy here. (${probe.reason})`),
        fingerprint: probe.fingerprint,
      };
    case 'no_certificate_for_name':
      return fails(`Something answers at this address, but it ended the secure connection. A proxy does so when it has no certificate for this name: check the name in the address and the proxy's configuration. (${probe.reason})`);
    case 'engine_behind_proxy_down':
      return fails('A proxy answers at this address, but it does not reach the engine. Is the engine running?');
    case 'unreachable':
      if (announced) return fails(`An engine announces itself at this address, but nothing answers. Most likely the firewall of its machine blocks the port: allow incoming TCP connections to it there. (${probe.reason})`);
      return fails(`Nothing answers at this address. The engine must be running and open to the network: "enabled = true" under [tls], or bind_address = "0.0.0.0", in its config.toml. (${probe.reason})`);
    case 'unclear':
      return fails(`The engine gave an unexpected answer: HTTP ${probe.status}.`);
  }
}
