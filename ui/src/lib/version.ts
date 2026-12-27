/** Whether the desktop app and the engine it uses fit together. In a browser they always do: the engine serves the page. */

export type Mismatch = 'app_too_old' | 'app_older' | 'engine_older';

/** `[major, minor, patch]`, or null if it is no version. */
function parse(version: string): number[] | null {
  const match = /^v?(\d+)\.(\d+)\.(\d+)/.exec(version.trim());
  return match && match.slice(1).map(Number);
}

/** Below zero if `a` is older than `b`, looking at the first `parts` numbers. */
function compare(a: number[], b: number[], parts: number): number {
  for (let i = 0; i < parts; i += 1) if (a[i] !== b[i]) return a[i] - b[i];
  return 0;
}

/**
 * How the versions differ, or null if they fit. Patch releases do not change
 * what the app and the engine say to each other. `minApp` is the oldest app the
 * engine works with, by its own account.
 */
export function versionMismatch(app: string, engine: string, minApp?: string | null): Mismatch | null {
  const [a, e, min] = [parse(app), parse(engine), parse(minApp ?? '')];
  if (!a || !e) return null;
  if (min && compare(a, min, 3) < 0) return 'app_too_old';
  const order = compare(a, e, 2);
  return order === 0 ? null : order < 0 ? 'app_older' : 'engine_older';
}

/** One sentence for the user. `machine` is where the engine runs. */
export function describeMismatch(
  mismatch: Mismatch,
  versions: { app: string; engine: string; minApp?: string | null },
  machine: string,
): string {
  switch (mismatch) {
    case 'app_too_old':
      return `This app (${versions.app}) is too old for the engine on ${machine}, which needs ${versions.minApp} or later. Update the app.`;
    case 'app_older':
      return `This app (${versions.app}) is older than the engine on ${machine} (${versions.engine}). Update the app if something does not work.`;
    case 'engine_older':
      return `The engine on ${machine} (${versions.engine}) is older than this app (${versions.app}). Update the engine if something does not work.`;
  }
}
