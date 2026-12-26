/** Which daemon this UI talks to. The only place that knows its address. */

/** The desktop app and `vite dev` are served from elsewhere and use the daemon on this machine. */
const LOCAL_DAEMON = 'http://localhost:11430';
const VITE_DEV_ORIGIN = 'http://localhost:1420';

/** Whether the desktop shell hosts this page. It sets these globals before any script of ours runs. */
export function isDesktop(): boolean {
  return (
    typeof window !== 'undefined' && ('__TAURI_INTERNALS__' in window || '__TAURI__' in window)
  );
}

/** Base URL of the daemon, without a trailing slash. */
export function baseUrl(): string {
  if (typeof window === 'undefined' || isDesktop() || window.location.origin === VITE_DEV_ORIGIN) {
    return LOCAL_DAEMON;
  }
  // The daemon served this page at /ui.
  return window.location.origin;
}

/** `host:port` of the daemon, for display. */
export function engineAddress(): string {
  return baseUrl().replace(/^https?:\/\//, '');
}
