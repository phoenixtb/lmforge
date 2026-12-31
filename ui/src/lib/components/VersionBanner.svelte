<script lang="ts">
  /** Desktop app only: says that the app and the engine are of different versions. */
  import { getVersion } from '@tauri-apps/api/app';
  import { getHealth } from '#lib/api.ts';
  import { engineMachine, isDesktop } from '#lib/connection.ts';
  import { daemonOnline } from '#lib/stores/status.ts';
  import { describeMismatch, versionMismatch } from '#lib/version.ts';

  let warning = $state<string | null>(null);
  /** Another text, after an update of either side, is shown again. */
  let dismissed = $state<string | null>(null);

  async function check() {
    try {
      const [app, health] = await Promise.all([getVersion(), getHealth()]);
      const versions = { app, engine: health.version, minApp: health.min_ui_version };
      const mismatch = versionMismatch(versions.app, versions.engine, versions.minApp);
      warning = mismatch && describeMismatch(mismatch, versions, engineMachine());
    } catch {
      // The engine went away again; the next time it is there, this runs again.
    }
  }

  // Each time the engine comes back, it may have been updated.
  $effect(() => {
    if ($daemonOnline && isDesktop()) void check();
  });
</script>

{#if warning && warning !== dismissed}
  <div class="version-banner" role="status">
    <span>{warning}</span>
    <button type="button" class="btn btn--ghost btn--sm" onclick={() => (dismissed = warning)}>Dismiss</button>
  </div>
{/if}

<style>
  .version-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 16px;
    font-size: 12.5px;
    color: var(--text);
    background: var(--warn-dim);
    border-bottom: 1px solid var(--warn);
  }
  .btn { flex-shrink: 0; }
</style>
