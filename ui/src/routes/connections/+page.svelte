<svelte:head><title>LMForge — Engines</title></svelte:head>

<script lang="ts">
  /** Desktop app only: the engines the app knows. A browser talks to the engine that served the page. */
  import { refreshAll } from '$app/navigation';
  import { getVersion } from '@tauri-apps/api/app';
  import ConfirmDialog from '#lib/components/ConfirmDialog.svelte';
  import { setKey } from '#lib/auth.ts';
  import {
    describeProbe, findEngines, removeConnection, saveConnection, saveKey, startOver, switchTo, testConnection,
    type Connection, type Overview,
  } from '#lib/connections.ts';
  import { dragOnEmpty } from '#lib/drag.ts';
  import { toast } from '#lib/stores/toasts.ts';

  let { data }: { data: { connections: Overview | null } } = $props();
  const overview = $derived(data.connections);

  type Result = ReturnType<typeof describeProbe>;
  /** Test results by address. */
  let results = $state<Record<string, Result>>({});
  let testing = $state<string | null>(null);
  let removing = $state<Connection | null>(null);

  let form = $state<{ previous: Connection | null; name: string; address: string; key: string; certificate: string | null } | null>(null);
  let formResult = $state<Result | null>(null);
  let busy = $state(false);

  function edit(previous: Connection | null) {
    form = {
      previous, name: previous?.name ?? '', address: previous?.address ?? '', key: '',
      certificate: previous?.certificate ?? null,
    };
    formResult = null;
    found = null;
  }

  const probe = (at: Pick<Connection, 'address' | 'certificate'>, key: string | null, announced = false): Promise<Result> =>
    testConnection(at, key).then(
      async (result) => describeProbe(result, await getVersion(), announced),
      (e) => ({ ok: false, text: String(e) }),
    );

  async function test(connection: Connection) {
    const { address } = connection;
    testing = address;
    delete results[address]; // a certificate must not be trusted on an old result
    results[address] = await probe(connection, null);
    testing = null;
  }

  async function trust(connection: Connection, certificate: string) {
    try {
      const saved = await saveConnection({ ...connection, certificate }, connection.address);
      await refreshAll();
      await test(saved);
    } catch (e) {
      results[connection.address] = { ok: false, text: String(e) };
    }
  }

  async function testForm() {
    if (!form) return;
    const { address, certificate, key } = form;
    busy = true;
    formResult = null;
    const announced = found?.some((engine) => engine.address === address);
    const result = await probe({ address, certificate }, key.trim() || null, announced);
    busy = false;
    // The user may have typed on meanwhile, or closed the form.
    if (form?.address === address && form.certificate === certificate) formResult = result;
  }

  /** Engines found on the network that are not in the list; null before a search. */
  let found = $state<Connection[] | null>(null);
  let searching = $state(false);

  async function find() {
    searching = true;
    try {
      const known = overview?.all.map((connection) => connection.address) ?? [];
      found = (await findEngines()).filter(({ address }) => !known.includes(address));
    } catch (e) {
      formResult = { ok: false, text: `Could not search the network: ${e}` };
    }
    searching = false;
  }

  function choose({ name, address }: Connection) {
    if (!form) return;
    newAddress();
    form.name = name;
    form.address = address;
    return testForm();
  }

  /** What was trusted and found out belongs to the address before. */
  function newAddress() {
    if (form) form.certificate = null;
    formResult = null;
  }

  function trustInForm(certificate: string) {
    if (!form) return;
    form.certificate = certificate;
    return testForm();
  }

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (!form || busy || !overview) return;
    const { previous, name, address, certificate } = form;
    const key = form.key.trim();
    const inUse = previous?.address === overview.active.address;
    busy = true;
    try {
      const saved = await saveConnection({ name, address, certificate }, previous?.address);
      const moved = previous !== null && previous.address !== saved.address;
      if (key && inUse && !moved) {
        await setKey(key);
      } else if (key) {
        const notStored = await saveKey(saved.address, key);
        if (notStored) toast.warn(`The key is kept only until the app closes: ${notStored}`, 10_000);
      }
      form = null;
      delete results[saved.address];
      if (inUse && moved) return startOver();
      await refreshAll();
    } catch (e) {
      formResult = { ok: false, text: String(e) };
    } finally {
      busy = false;
    }
  }

  async function remove() {
    const gone = removing;
    removing = null;
    if (!gone) return;
    const inUse = gone.address === overview?.active.address;
    try {
      await removeConnection(gone.address);
    } catch (e) {
      toast.error(String(e), 10_000);
    }
    if (inUse) startOver();
    else await refreshAll();
  }

  const use = ({ address }: Connection) =>
    switchTo(address).catch((e) => toast.error(`Could not switch: ${e}`));
</script>

{#snippet compare(fingerprint: string, known: boolean, accept: (fingerprint: string) => unknown)}
  <div class="compare">
    <p>
      {#if known}
        This is not the certificate you trusted before. If nobody renewed it on the engine's machine, somebody else may be answering.
      {:else}
        An engine that made its certificate itself is trusted by comparing the fingerprint.
      {/if}
      Run <code>lmforge tls</code> on the engine's machine. Trust the certificate only if it shows the same:
    </p>
    <p class="mono fingerprint">{fingerprint}</p>
    <button type="button" class="btn btn--ghost btn--sm" onclick={() => accept(fingerprint)}>Trust this certificate</button>
  </div>
{/snippet}

<div class="page">
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="toolbar" data-tauri-drag-region onpointerdown={dragOnEmpty}><h1>Engines</h1></div>

  <div class="body">
    {#if !overview}
      <p class="lead">This page belongs to the desktop app. A browser uses the engine whose address it opened.</p>
    {:else}
      <p class="lead">The app works with one engine at a time: the one on this computer, or one on another machine.</p>
      {#if overview.problem}<p class="result" role="alert">{overview.problem}</p>{/if}

      <ul>
        {#each overview.all as connection (connection.address)}
          {const { name, address } = $derived(connection)}
          {const active = $derived(address === overview.active.address)}
          {const result = $derived(results[address])}
          <li class={{ active }} aria-label={name}>
            <div class="row">
              <div class="who">
                <span class="name">{name}{#if active}<span class="badge">In use</span>{/if}</span>
                <span class="address mono">{address}</span>
              </div>
              {#if !active}
                <button type="button" class="btn btn--primary btn--sm" onclick={() => use(connection)}>Use</button>
              {/if}
              <button type="button" class="btn btn--ghost btn--sm" onclick={() => test(connection)} disabled={testing !== null}>
                {testing === address ? 'Testing…' : 'Test'}
              </button>
              {#if address !== overview.local}
                <button type="button" class="btn btn--ghost btn--sm" onclick={() => edit(connection)}>Edit</button>
                <button type="button" class="btn btn--ghost btn--sm" onclick={() => (removing = connection)}>Remove</button>
              {/if}
            </div>
            <p class={['result', { ok: result?.ok }]} role="status">{result?.text ?? ''}</p>
            {#if result?.fingerprint && address !== overview.local}
              {@render compare(result.fingerprint, !!connection.certificate, (it) => trust(connection, it))}
            {/if}
          </li>
        {/each}
      </ul>

      {#if form}
        <form onsubmit={save}>
          <h2>{form.previous ? `Edit ${form.previous.name}` : 'Add an engine'}</h2>
          {#if !form.previous}
            <div class="find">
              <button type="button" class="btn btn--ghost btn--sm" onclick={find} disabled={searching}>
                {searching ? 'Searching…' : 'Find engines on this network'}
              </button>
              <div role="status">
                {#if found?.length === 0}
                  <p class="hint">No other engine answered. Engines announce themselves when <code>[tls]</code> is enabled in their config.toml, and some networks and firewalls hold this back. Enter the address instead.</p>
                {:else if found}
                  <p class="hint">Choose one, then enter its key:</p>
                  {#each found as engine (engine.address)}
                    <button type="button" class="btn btn--ghost btn--sm" onclick={() => choose(engine)}>
                      {engine.name} <span class="mono">{engine.address}</span>
                    </button>
                  {/each}
                {/if}
              </div>
            </div>
          {/if}
          <label for="c-address">Address</label>
          <!-- svelte-ignore a11y_autofocus -->
          <input id="c-address" class="mono" bind:value={form.address} oninput={newAddress} placeholder="192.168.1.20 or https://engine.example.com" required autofocus autocomplete="off" spellcheck="false" />
          <label for="c-name">Name</label>
          <input id="c-name" bind:value={form.name} placeholder="Optional" autocomplete="off" />
          <label for="c-key">Key</label>
          <input id="c-key" type="password" bind:value={form.key} autocomplete="off" spellcheck="false" aria-describedby="c-key-hint" />
          <p id="c-key-hint" class="hint">
            {#if form.previous}Leave empty to keep the saved key. A new address needs its key again.{:else}The engine's <code>api_key</code> or <code>admin_key</code>, if it has one.{/if}
            It goes to the key store of this computer.
          </p>
          <p class={['result', { ok: formResult?.ok }]} role="status">{formResult?.text ?? ''}</p>
          {#if formResult?.fingerprint}
            {@render compare(formResult.fingerprint, !!form.certificate, trustInForm)}
          {/if}
          <div class="actions">
            <button type="button" class="btn btn--ghost btn--sm" onclick={testForm} disabled={busy || !form.address.trim()}>Test connection</button>
            <span class="gap"></span>
            <button type="button" class="btn btn--ghost btn--sm" onclick={() => (form = null)}>Cancel</button>
            <button type="submit" class="btn btn--primary btn--sm" disabled={busy}>Save</button>
          </div>
        </form>
      {:else}
        <button type="button" class="btn btn--primary btn--sm" onclick={() => edit(null)}>Add an engine…</button>
      {/if}
    {/if}
  </div>
</div>

<ConfirmDialog
  open={removing !== null}
  title={`Remove ${removing?.name ?? ''}?`}
  message="The app forgets this engine and its key. The engine itself is not changed."
  confirmLabel="Remove"
  onconfirm={remove}
  oncancel={() => (removing = null)}
/>

<style>
  .page { display: flex; flex-direction: column; height: 100%; overflow: hidden; }
  .toolbar {
    height: var(--toolbar-h); display: flex; align-items: center; flex-shrink: 0;
    padding: 0 20px; border-bottom: 1px solid var(--border);
  }
  h1 { font-size: 14px; font-weight: 600; color: var(--text); }
  h2 { font-size: 13px; font-weight: 600; color: var(--text); margin: 0 0 4px; }
  .body { flex: 1; overflow-y: auto; padding: 16px 20px; max-width: 720px; }
  .lead { font-size: 12.5px; color: var(--text-2); margin: 0 0 14px; }
  ul { list-style: none; margin: 0 0 14px; padding: 0; display: flex; flex-direction: column; gap: 8px; }
  li, form {
    background: var(--surface-2); border: 1px solid var(--border);
    border-radius: var(--radius-lg); padding: 10px 14px;
  }
  li.active { border-color: var(--accent); }
  .row { display: flex; align-items: center; gap: 6px; }
  .who { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 2px; }
  .name { font-size: 13px; font-weight: 500; color: var(--text); }
  .badge { margin-left: 8px; font-size: 10.5px; color: var(--accent-2); }
  .address { font-size: 11px; color: var(--text-2); overflow: hidden; text-overflow: ellipsis; user-select: text; }
  .result { margin: 6px 0 0; font-size: 12px; line-height: 1.5; color: color-mix(in srgb, var(--danger) 75%, white); user-select: text; }
  .result.ok { color: var(--success); }
  .result:empty { display: none; }
  .find, .find [role='status'] { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
  .find .hint { flex-basis: 100%; }
  .compare { margin-top: 8px; font-size: 12px; line-height: 1.5; color: var(--text-2); }
  .compare p { margin: 0 0 6px; }
  .fingerprint { color: var(--text); overflow-wrap: anywhere; user-select: text; }
  form { display: flex; flex-direction: column; gap: 6px; }
  label { font-size: 12px; color: var(--text-2); margin-top: 4px; }
  input {
    background: var(--surface-3); color: var(--text);
    border: 1px solid var(--border-2); border-radius: var(--radius-sm);
    padding: 7px 10px; font-size: 12.5px;
  }
  input:focus-visible { outline: 2px solid var(--accent); outline-offset: 1px; }
  .hint { margin: 0; font-size: 11.5px; color: var(--text-2); }
  .actions { display: flex; gap: 6px; margin-top: 6px; }
  .gap { flex: 1; }
</style>
