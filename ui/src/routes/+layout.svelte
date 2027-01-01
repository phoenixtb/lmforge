<script lang="ts">
  import { onMount, onDestroy, type Snippet } from 'svelte';
  import { asset } from '$app/paths';
  import '../app.css';
  import Sidebar from '#lib/components/Sidebar.svelte';
  import ToastContainer from '#lib/components/ToastContainer.svelte';
  import MigrationBanner from '#lib/components/MigrationBanner.svelte';
  import KeyBanner from '#lib/components/KeyBanner.svelte';
  import VersionBanner from '#lib/components/VersionBanner.svelte';
  import KeyDialog from '#lib/components/KeyDialog.svelte';
  import { statusStore, daemonOnline, isConnecting } from '#lib/stores/status.ts';
  import { loadHardware } from '#lib/stores/hardware.ts';
  import { startSysInfoPolling, stopSysInfoPolling } from '#lib/stores/sysinfo.ts';
  import { followStatus, isReachable, normalizeStatus } from '#lib/api.ts';
  import { page } from '$app/state';
  import ConnectionSwitcher from '#lib/components/ConnectionSwitcher.svelte';
  import { keyHeldByApp, onKeyEntered } from '#lib/auth.ts';
  import { engineAddress, engineMachine, isDesktop, managesThisComputer } from '#lib/connection.ts';
  import { listConnections, type Overview } from '#lib/connections.ts';

  interface Props {
    data: { connections: Overview | null };
    children: Snippet;
  }

  let { data, children }: Props = $props();

  let unlistenKey: (() => void) | null = null;
  let unlistenHealth: (() => void) | null = null;
  let unlistenStatus: (() => void) | null = null;
  let healthPollTimer: ReturnType<typeof setInterval> | null = null;
  let closeStatusStream: (() => void) | null = null;
  let hwRetryTimer: ReturnType<typeof setTimeout> | null = null;
  let destroyed = false;
  let starting = $state(false);
  let startError: string | null = $state(null);
  // Hide the in-app "Start Engine" button outside Tauri — `invoke` is not
  // available in a plain browser, so the fallback CLI hint is all we can
  // offer.
  let canStartEngine = $state(false);
  let hardwareLoaded = false;

  let online = $derived($daemonOnline);
  let connecting = $derived($isConnecting);

  async function tryLoadHardware(attempts = 0): Promise<void> {
    try { await loadHardware(); hardwareLoaded = true; }
    catch {
      if (!destroyed && attempts < 5) {
        const delay = Math.min(1000 * 2 ** attempts, 16000);
        hwRetryTimer = setTimeout(() => tryLoadHardware(attempts + 1), delay);
      }
    }
  }

  async function startEngine() {
    starting = true;
    startError = null;
    try {
      const tauriCore = await import('@tauri-apps/api/core');
      await tauriCore.invoke('start_engine');
    } catch (e: unknown) {
      startError = String(e);
    } finally {
      starting = false;
    }
  }

  // ── Tauri-mode wiring (preferred when available) ────────────────────────
  async function setupTauriMode() {
    canStartEngine = managesThisComputer();
    const { listen } = await import('@tauri-apps/api/event');
    // At start the key store may answer after the page is there. Listen first, then ask:
    // the other way round a key that arrives in between goes unnoticed.
    unlistenKey = await listen('lf:key', keyHeldByApp);
    if ((await listConnections()).has_key) keyHeldByApp();

    unlistenHealth = await listen<{ online: boolean }>('lf:health', (event) => {
      const wasOnline = $daemonOnline === true;
      daemonOnline.set(event.payload.online);
      if (event.payload.online) {
        // loadHardware + startPolling only on first online transition, not every tick
        if (!wasOnline) {
          tryLoadHardware();
          startSysInfoPolling();
        }
      } else {
        stopSysInfoPolling();
      }
    });

    type RawStatus = Parameters<typeof normalizeStatus>[0];
    unlistenStatus = await listen<RawStatus>('lf:status', (event) => {
      statusStore.set(normalizeStatus(event.payload));
    });
  }

  // ── Browser-mode wiring (vite dev tab or /ui served by daemon) ──────────
  // Mirrors the rust-side Tauri loop: poll GET /health every 2 s, and follow
  // GET /lf/status/stream for live engine state.
  function setupBrowserMode() {
    const setOnline = (nowOnline: boolean) => {
      const wasOnline = $daemonOnline === true;
      daemonOnline.set(nowOnline);
      if (nowOnline === wasOnline) return;
      if (nowOnline) {
        tryLoadHardware();
        startSysInfoPolling();
        closeStatusStream = followStatus((status) => statusStore.set(status));
      } else {
        stopSysInfoPolling();
        closeStatusStream?.();
        closeStatusStream = null;
      }
    };
    const pollHealth = async () => {
      const reachable = await isReachable();
      if (!destroyed) setOnline(reachable);
    };
    pollHealth();
    healthPollTimer = setInterval(pollHealth, 2000);
  }

  const stopWaitingForKey = onKeyEntered(() => {
    if (!hardwareLoaded) tryLoadHardware();
  });

  onMount(async () => {
    if (isDesktop()) {
      await setupTauriMode();
    } else {
      setupBrowserMode();
    }
  });

  onDestroy(() => {
    destroyed = true;
    unlistenKey?.();
    unlistenHealth?.();
    unlistenStatus?.();
    if (hwRetryTimer) clearTimeout(hwRetryTimer);
    if (healthPollTimer) clearInterval(healthPollTimer);
    closeStatusStream?.();
    stopWaitingForKey();
    stopSysInfoPolling();
  });
</script>

{#if data.connections && page.route.id === '/connections'}
  <!-- Must work without an engine: this is where a wrong address is corrected. -->
  <div class="app-shell">
    <Sidebar connections={data.connections} />
    <main class="content-region">{@render children()}</main>
    <ToastContainer />
  </div>

{:else if connecting}
  <!-- ── Connecting splash (first 2-4s before first health event) ── -->
  <div class="daemon-screen">
    <div class="daemon-card">
      <img src={asset('lmforge-logo.png')} alt="LMForge" class="lf-logo" />
      <h1>LMForge</h1>
      <p class="status-line connecting">Connecting to {data.connections ? engineMachine() : 'engine'}…</p>
      <div class="spinner"></div>
      {#if data.connections}<ConnectionSwitcher connections={data.connections} />{/if}
    </div>
  </div>

{:else if online === false}
  <!-- ── Engine offline screen ── -->
  <div class="daemon-screen">
    <div class="daemon-card">
      <img src={asset('lmforge-logo.png')} alt="LMForge" class="lf-logo offline" />
      <h1>LMForge</h1>
      {#if data.connections}<ConnectionSwitcher connections={data.connections} />{/if}
      <p class="status-line offline">{canStartEngine ? 'Engine not running' : 'Engine not reachable'}</p>
      <p class="hint">
        The LMForge engine is not reachable at <code>{engineAddress()}</code>.<br>
        {#if canStartEngine}Start it below, or run{:else}Run{/if} <code>lmforge start</code> in a terminal
        {#if !canStartEngine}on that machine{/if}.
      </p>

      {#if startError}
        <p class="start-error">{startError}</p>
      {/if}

      {#if canStartEngine}
        <button class="start-btn" onclick={startEngine} disabled={starting}>
          {#if starting}
            <span class="btn-spinner"></span> Starting…
          {:else}
            ▶ Start Engine
          {/if}
        </button>
      {/if}

      <p class="hint-small">
        {#if canStartEngine}
          Or install as a service so it starts automatically:<br>
        {:else}
          Start it from a terminal, or install it as a system service:<br>
        {/if}
        <code>lmforge service install</code>
      </p>
    </div>
  </div>

{:else}
  <!-- ── Normal app shell ── -->
  <div class="app-shell">
    <Sidebar connections={data.connections} />
    <main class="content-region">
      <KeyBanner />
      <VersionBanner />
      <MigrationBanner />
      {@render children()}
    </main>
    <ToastContainer />
  </div>
{/if}

<KeyDialog />

<style>
  /* ── App shell (normal state) ─────────────────────────────────── */
  :global(body) { margin: 0; padding: 0; }

  .app-shell {
    display: flex;
    height: 100vh; width: 100vw;
    overflow: hidden;
    background: transparent;
  }
  .content-region {
    flex: 1; display: flex; flex-direction: column;
    overflow: hidden; background: var(--content-bg);
    position: relative; /* positioning context for the global download line */
  }

  /* ── Daemon offline / connecting screens ──────────────────────── */
  .daemon-screen {
    display: flex; align-items: center; justify-content: center;
    height: 100vh; width: 100vw;
    background: var(--bg, #0f1117);
  }

  .daemon-card {
    display: flex; flex-direction: column; align-items: center;
    gap: 12px; padding: 40px 48px;
    background: var(--surface, rgba(255,255,255,0.04));
    border: 1px solid var(--border, rgba(255,255,255,0.08));
    border-radius: 16px;
    max-width: 400px; width: 90%;
    text-align: center;
  }

  .lf-logo {
    width: 72px;
    height: 72px;
    border-radius: 16px;
    object-fit: contain;
    filter: drop-shadow(0 0 20px rgba(90, 160, 255, 0.45));
  }
  .lf-logo.offline {
    filter: grayscale(1) opacity(0.45);
  }

  .daemon-card h1 {
    margin: 0; font-size: 22px; font-weight: 700;
    color: var(--text, #e8eaf0); letter-spacing: -0.5px;
  }

  .status-line {
    margin: 0; font-size: 13px; font-weight: 500;
  }
  .status-line.connecting { color: var(--text-2, #9ca3af); }
  .status-line.offline    { color: var(--warn, #fbbf24); }

  .hint {
    margin: 0; font-size: 12px; color: var(--text-3, #6b7280);
    line-height: 1.6;
  }
  .hint code, .hint-small code {
    font-family: 'JetBrains Mono', 'Fira Code', monospace;
    background: rgba(255,255,255,0.06); padding: 1px 5px;
    border-radius: 4px; font-size: 11px;
  }
  .hint-small {
    margin: 4px 0 0; font-size: 11px;
    color: var(--text-3, #6b7280); line-height: 1.6;
  }

  .start-btn {
    display: flex; align-items: center; justify-content: center; gap: 7px;
    padding: 10px 24px; border-radius: 8px; border: none; cursor: pointer;
    background: var(--accent, #6ee7b7); color: #0f1117;
    font-size: 13px; font-weight: 700; letter-spacing: 0.2px;
    transition: opacity 150ms, transform 150ms;
    min-width: 160px;
  }
  .start-btn:hover:not(:disabled) { opacity: 0.88; transform: translateY(-1px); }
  .start-btn:disabled { opacity: 0.45; cursor: default; }

  .start-error {
    margin: 0; font-size: 11.5px; color: var(--danger, #f87171);
    background: rgba(248,113,113,0.08); padding: 8px 12px;
    border-radius: 6px; border: 1px solid rgba(248,113,113,0.2);
    text-align: left; width: 100%; box-sizing: border-box;
  }

  /* Spinners */
  .spinner {
    width: 20px; height: 20px; border-radius: 50%;
    border: 2px solid rgba(110,231,183,0.2);
    border-top-color: var(--accent, #6ee7b7);
    animation: spin 0.8s linear infinite;
  }
  .btn-spinner {
    width: 12px; height: 12px; border-radius: 50%;
    border: 2px solid rgba(15,17,23,0.3);
    border-top-color: #0f1117;
    animation: spin 0.8s linear infinite;
    display: inline-block;
  }
  @keyframes spin { to { transform: rotate(360deg); } }
</style>
