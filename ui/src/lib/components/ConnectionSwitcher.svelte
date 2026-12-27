<script lang="ts">
  /** Desktop app only: which engine the app uses. Another choice loads the page again. */
  import { goto } from '$app/navigation';
  import { resolve } from '$app/paths';
  import { switchTo, type Overview } from '$lib/connections';
  import { toast } from '$lib/stores/toasts';

  let { connections }: { connections: Overview } = $props();
  let switching = $state(false);

  async function choose(event: Event & { currentTarget: HTMLSelectElement }) {
    const select = event.currentTarget;
    switching = true;
    try {
      await switchTo(select.value);
    } catch (e) {
      select.value = connections.active.address;
      toast.error(`Could not switch: ${e}`);
      switching = false;
    }
  }
</script>

<div class="switcher">
  <select aria-label="Engine" value={connections.active.address} onchange={choose} disabled={switching}>
    {#each connections.all as { name, address } (address)}
      <option value={address}>{name}</option>
    {/each}
  </select>
  <button type="button" class="btn btn--ghost btn--sm" onclick={() => goto(resolve('/connections'))}>Manage…</button>
</div>

<style>
  .switcher { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
  select {
    /* In the narrow sidebar the button moves below, so that the name stays readable. */
    flex: 1 1 110px; min-width: 0;
    background: var(--surface-3); color: var(--text);
    border: 1px solid var(--border-2); border-radius: var(--radius-sm);
    padding: 5px 6px; font-size: 12px;
  }
  select:focus-visible { outline: 2px solid var(--accent); outline-offset: 1px; }
</style>
