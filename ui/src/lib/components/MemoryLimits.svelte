<script lang="ts">
  /** Settings → Memory: how much memory loaded models may take together. */
  import { onMount, untrack } from 'svelte';
  import { getConfig, getHardware, getSysInfo, postConfig, type LfConfig } from '#lib/api.ts';
  import { engineMachine, managesThisComputer } from '#lib/connection.ts';
  import { limitsOf, memoryOf, parseLimit, whyNoLimits, withLimits, type Memory } from '#lib/memory.ts';
  import { toast } from '#lib/stores/toasts.ts';

  let { config, engineId, restartNeeded, restarting, onsaved, onrestart }: {
    config: LfConfig;
    engineId: string;
    restartNeeded: boolean;
    restarting: boolean;
    onsaved: (config: LfConfig, restartNeeded: boolean) => void;
    onrestart: () => void;
  } = $props();

  const thisComputer = managesThisComputer();
  const show = (gb: number | null) => (gb === null ? '' : String(gb));
  const saved = $derived(limitsOf(config));
  let typed = $state(untrack(() => ({ gpu: show(limitsOf(config).gpu), system: show(limitsOf(config).system) })));
  let saving = $state(false);
  /** Version 0.3.1 applies limits after a restart, but does not say that one is needed. */
  let engineTells = true;
  let memory = $state<ReturnType<typeof memoryOf> | null>(null);
  let unified = $state(false);

  const gpu = $derived(parseLimit(typed.gpu));
  const system = $derived(parseLimit(typed.system));
  const reason = $derived(whyNoLimits(config, engineId));
  const changed = $derived(gpu !== saved.gpu || system !== saved.system);
  const valid = $derived(gpu !== undefined && system !== undefined);

  onMount(async () => {
    try {
      const [hardware, now] = await Promise.all([getHardware(), getSysInfo().catch(() => null)]);
      unified = hardware.unified_mem;
      memory = memoryOf(hardware, now);
    } catch {
      /* The limits can be set without knowing the machine. */
    }
  });

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (gpu === undefined || system === undefined || saving) return;
    saving = true;
    try {
      // Read again: the page may be open since long before.
      const next = withLimits(await getConfig(), { gpu, system });
      const { restart_required } = await postConfig(next);
      if (changed && !restartNeeded && !restart_required) engineTells = false;
      onsaved(next, restart_required || !engineTells);
      toast.success(gpu === null && system === null ? 'Memory limits removed' : 'Memory limits saved');
    } catch (e) {
      toast.error(`Failed to save: ${e}`);
    } finally {
      saving = false;
    }
  }

  const about = ({ total, free }: Memory) =>
    `${total.toFixed(1)} GB installed${free === null ? '' : `, ${free.toFixed(1)} GB free now`}.`;
</script>

{#snippet field(kind: 'gpu' | 'system', label: string, what: Memory | undefined, limit: number | null | undefined)}
  {const id = $derived(`${kind}-limit`)}
  <div class="row">
    <div class="labels">
      <label for={id}>{label}</label>
      {#if what}<span class="hint">{about(what)}</span>{/if}
    </div>
    <div class="value">
      <input
        {id} bind:value={typed[kind]} disabled={reason !== null} placeholder="No limit" inputmode="decimal" autocomplete="off"
        aria-invalid={limit === undefined} aria-describedby="{id}-note"
      />
      <span aria-hidden="true">GB</span>
    </div>
    <p id="{id}-note" class={['note', { wrong: limit === undefined }]} role="status">
      {#if limit === undefined}
        Enter a number above 0, or nothing for no limit.
      {:else if limit !== null && what && limit >= what.total}
        This machine has no more than that, so the limit changes nothing.
      {:else if limit !== null && what && !unified}
        Leaves at least {(what.total - limit).toFixed(1)} GB for other programs.
      {/if}
    </p>
  </div>
{/snippet}

<section>
  <h2>Memory</h2>
  <p class="lead">
    The most memory that loaded models may take together on <strong>{engineMachine()}</strong>. Without a limit,
    LMForge uses what is free. Set one to keep memory for other programs.
  </p>

  {#if reason}<p class="alert">{reason}</p>{/if}
  {#if restartNeeded}
    <div class="alert alert--warn" role="status">
      <span>
        {#if thisComputer}A saved change starts to work after a restart. Running requests stop, and models load again when needed.
        {:else}A saved change starts to work after a restart. Run <code>lmforge service restart</code> on {engineMachine()}.{/if}
      </span>
      {#if thisComputer}
        <button type="button" class="btn btn--primary btn--sm" onclick={onrestart} disabled={restarting}>
          {restarting ? 'Restarting…' : 'Restart'}
        </button>
      {/if}
    </div>
  {/if}

  <form onsubmit={save}>
    {#if !memory || memory.gpu}
      {@render field('gpu', 'GPU memory limit', memory?.gpu ?? undefined, gpu)}
    {/if}
    {@render field('system', 'System memory limit', memory?.system, system)}
    {#if unified}<p class="hint">This machine has one memory for the processor and the GPU, so the lower limit counts.</p>{/if}
    <div class="actions">
      <button type="submit" class="btn btn--primary btn--sm" disabled={reason !== null || saving || !changed || !valid}>
        {saving ? 'Saving…' : 'Save'}
      </button>
    </div>
  </form>

  <div class="card">
    <h3>What a limit does</h3>
    <ul>
      <li>Idle models are unloaded to stay below it. A model that does not fit is refused.</li>
      <li>With a GPU limit, chat models get a shorter context, and no draft model speeds them up.</li>
      <li>Several models at once need room for all of them: a chat model alone can fill the whole limit.</li>
    </ul>
  </div>
</section>

<style>
  section { display: flex; flex-direction: column; gap: 20px; }
  form { display: flex; flex-direction: column; gap: 10px; }
  h2 { font-size: 15px; font-weight: 600; color: var(--text); margin: 0; }
  h3 { font-size: 12px; font-weight: 600; color: var(--text); margin: 0; }
  .lead { font-size: 12.5px; color: var(--text-2); line-height: 1.6; margin: 0; }
  .row, .card { background: var(--surface-2); border: 1px solid var(--border); border-radius: var(--radius-lg); padding: 14px 16px; }
  .row { display: grid; grid-template-columns: 1fr auto; gap: 4px 16px; align-items: center; }
  .labels { display: flex; flex-direction: column; gap: 3px; }
  label { font-size: 12.5px; font-weight: 600; color: var(--text); }
  .hint, .note { font-size: 11.5px; color: var(--text-2); line-height: 1.5; margin: 0; }
  .note { grid-column: 1 / -1; }
  .note:empty { display: none; }
  .wrong { color: color-mix(in srgb, var(--danger) 75%, white); }
  .value { display: flex; align-items: center; gap: 8px; font-size: 12px; color: var(--text-2); }
  input {
    width: 96px; padding: 7px 10px; text-align: right;
    background: var(--surface-3); border: 1px solid var(--border-2); border-radius: var(--radius-sm);
    color: var(--text); font-family: var(--font-mono); font-size: 12px;
  }
  input:focus-visible { outline: 2px solid var(--accent); outline-offset: -1px; }
  input[aria-invalid='true'] { border-color: var(--danger); }
  input:disabled { opacity: 0.5; }
  .actions { display: flex; justify-content: flex-end; }
  .card { background: var(--surface); }
  ul { margin: 8px 0 0; padding-left: 18px; font-size: 12px; color: var(--text-2); line-height: 1.6; }
  .alert {
    display: flex; align-items: center; justify-content: space-between; gap: 12px; margin: 0; padding: 10px 14px;
    background: var(--surface-2); border: 1px solid var(--border-2); border-radius: var(--radius-sm);
    font-size: 12px; line-height: 1.5; color: var(--text);
  }
  .alert--warn { border-color: rgba(240, 175, 80, 0.45); }
  code { font-family: var(--font-mono); font-size: 11px; background: var(--surface-3); padding: 1px 4px; border-radius: 3px; }
</style>
