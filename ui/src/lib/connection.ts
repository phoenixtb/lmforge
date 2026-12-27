/** Which daemon this UI talks to. The only place that knows its address. */

/** The desktop app and `vite dev` are served from elsewhere and use the daemon on this machine. */
const LOCAL_DAEMON = 'http://localhost:11430';
const VITE_DEV_ORIGIN = 'http://localhost:1420';

/** The engine the desktop app uses. */
export interface DesktopEngine {
  name: string;
  address: string;
  /** The engine on this computer, which the app can also start and stop. */
  local: boolean;
}

let desktopEngine: DesktopEngine = { name: 'This computer', address: LOCAL_DAEMON, local: true };

/** Called once, before the first page is shown. Another engine means a new page load. */
export function setDesktopEngine(engine: DesktopEngine): void {
  desktopEngine = engine;
}

/** Whether the desktop shell hosts this page. It sets these globals before any script of ours runs. */
export function isDesktop(): boolean {
  return (
    typeof window !== 'undefined' && ('__TAURI_INTERNALS__' in window || '__TAURI__' in window)
  );
}

/**
 * Whether the app may start the engine and open folders of its machine. Not the
 * same as a loopback address, which a tunnel to another machine has too.
 */
export const managesThisComputer = (): boolean => isDesktop() && desktopEngine.local;

/** Base URL of the daemon, without a trailing slash. */
export function baseUrl(): string {
  if (isDesktop()) return desktopEngine.address;
  if (typeof window === 'undefined' || window.location.origin === VITE_DEV_ORIGIN) {
    return LOCAL_DAEMON;
  }
  // The daemon served this page at /ui.
  return window.location.origin;
}

/** `host:port` of the daemon, for display. */
export function engineAddress(): string {
  return baseUrl().replace(/^https?:\/\//, '');
}

/** What to call the machine the daemon runs on. */
export function engineMachine(): string {
  return isDesktop() ? desktopEngine.name : engineAddress();
}
