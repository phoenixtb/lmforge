<script lang="ts">
  /**
   * Desktop app only: names the engine in use, and opens a menu to use or manage others.
   * Another choice loads the page again.
   */
  import { tick } from 'svelte';
  import { goto } from '$app/navigation';
  import { resolve } from '$app/paths';
  import { switchTo, type Overview } from '#lib/connections.ts';
  import { toast } from '#lib/stores/toasts.ts';

  let { connections }: { connections: Overview } = $props();
  const MENU_WIDTH = 240;
  const isLocal = $derived(connections.active.address === connections.local);
  let switching = $state(false);
  let open = $state(false);
  /** Fixed, because the sidebar cuts off what is wider than itself. */
  let place = $state('');
  let trigger: HTMLButtonElement;
  let menu = $state<HTMLDivElement>();

  const items = () => [...(menu?.querySelectorAll<HTMLButtonElement>('button') ?? [])];

  async function show() {
    const box = trigger.getBoundingClientRect();
    const above = box.top > window.innerHeight / 2;
    const left = Math.max(box.left + Math.min(0, (box.width - MENU_WIDTH) / 2), 6);
    place = `width: ${MENU_WIDTH}px; left: ${left}px; ${above ? `bottom: ${window.innerHeight - box.top + 6}px` : `top: ${box.bottom + 6}px`}`;
    open = true;
    await tick();
    (items().find((item) => item.ariaChecked === 'true') ?? items()[0])?.focus();
  }

  function close() {
    open = false;
    trigger.focus();
  }

  async function choose(address: string) {
    close();
    if (address === connections.active.address) return;
    switching = true;
    try {
      await switchTo(address);
    } catch (e) {
      toast.error(`Could not switch: ${e}`);
      switching = false;
    }
  }

  function manage() {
    close();
    goto(resolve('/connections'));
  }

  function move(event: KeyboardEvent) {
    const all = items();
    const at = all.indexOf(document.activeElement as HTMLButtonElement);
    const to = { ArrowDown: at + 1, ArrowUp: at - 1, Home: 0, End: -1 }[event.key];
    if (event.key === 'Escape') close();
    else if (event.key === 'Tab') open = false;
    else if (to !== undefined) all.at(to % all.length)?.focus();
    if (event.key === 'Escape' || to !== undefined) event.preventDefault();
  }

  function pressedOutside(event: PointerEvent) {
    const target = event.target as Node;
    if (open && !menu?.contains(target) && !trigger.contains(target)) open = false;
  }
</script>

<svelte:window onpointerdown={pressedOutside} onresize={() => (open = false)} />

{#snippet icon(address: string)}
  <svg class="icon" viewBox="0 0 24 24" aria-hidden="true">
    {#if address === connections.local}
      <path d="M4 5h16v11H4zM12 16v4M8.5 20h7" />
    {:else}
      <path d="M4 4.5h16v6H4zM4 13.5h16v6H4zM7.5 7.5h.01M7.5 16.5h.01M12 7.5h4.5M12 16.5h4.5" />
    {/if}
  </svg>
{/snippet}

<div class="switcher">
  <div class="labels">
    <span class="label">Select engine</span>
    <span class={['kind mono', { local: isLocal }]}><span class="dot"></span>{isLocal ? 'local' : 'remote'}</span>
  </div>
  <button
    type="button"
    class="trigger"
    bind:this={trigger}
    aria-haspopup="menu"
    aria-expanded={open}
    disabled={switching}
    onclick={() => (open ? close() : show())}
  >
    {@render icon(connections.active.address)}
    <span class="name"><span class="spoken">Engine: </span>{connections.active.name}</span>
    <svg class="chevrons" viewBox="0 0 24 24" aria-hidden="true"><path d="M8 9.5l4-4 4 4M8 14.5l4 4 4-4" /></svg>
  </button>
</div>

{#if open}
  <div class="menu" role="menu" tabindex="-1" aria-label="Engine" style={place} bind:this={menu} onkeydown={move}>
    {#each connections.all as { name, address } (address)}
      {const active = $derived(address === connections.active.address)}
      <button type="button" class="item" role="menuitemradio" aria-checked={active} tabindex="-1" onclick={() => choose(address)}>
        {@render icon(address)}
        <span class="text">
          <span class="name">{name}</span>
          <span class="address">{address.replace('http://', '')}</span>
        </span>
        {#if active}<svg class="check" viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12.5l4.5 4.5L19 7.5" /></svg>{/if}
      </button>
    {/each}
    <div class="line" role="separator"></div>
    <button type="button" class="item" role="menuitem" tabindex="-1" onclick={manage}>
      <svg class="icon" viewBox="0 0 24 24" aria-hidden="true"><path d="M4 8h9M19 8h1M4 16h1M11 16h9" /><circle cx="16" cy="8" r="2.5" /><circle cx="8" cy="16" r="2.5" /></svg>
      <span class="name">Manage engines…</span>
    </button>
  </div>
{/if}

<style>
  button { font-family: inherit; text-align: left; color: var(--text); background: none; border: none; cursor: pointer; }
  button:focus-visible { outline: 2px solid var(--accent); outline-offset: -1px; }
  svg { fill: none; stroke: currentColor; stroke-width: 2; stroke-linecap: round; stroke-linejoin: round; flex-shrink: 0; }

  .switcher { display: flex; flex-direction: column; gap: 4px; width: 100%; max-width: 240px; }
  .labels { display: flex; align-items: center; justify-content: space-between; gap: 6px; padding: 0 8px; white-space: nowrap; }
  .label { font-size: 11px; line-height: 14px; color: var(--text-2); }
  .kind { display: flex; align-items: center; gap: 5px; font-size: 10px; line-height: 14px; color: var(--text-2); }
  /* Not green, amber or red: those tell the state of the engine, in the row below. */
  .kind .dot { width: 6px; height: 6px; background: hsl(322, 78%, 68%); }
  .kind.local .dot { background: var(--accent-2); }
  /* The colours of the selected entry in the navigation. */
  .trigger {
    display: flex; align-items: center; gap: 7px;
    height: 28px; padding: 0 6px 0 8px;
    background: var(--accent-dim); border-radius: var(--radius-sm);
    transition: background 100ms ease;
  }
  .trigger:hover:not(:disabled), .trigger[aria-expanded='true'] { background: hsla(252, 87%, 67%, 0.24); }
  .trigger:disabled { opacity: 0.5; cursor: default; }
  .trigger .name { flex: 1; }
  .icon { width: 14px; height: 14px; color: var(--accent-2); }
  .chevrons { width: 12px; height: 12px; color: var(--text-2); }

  .spoken { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); }
  .text { flex: 1; min-width: 0; display: flex; flex-direction: column; }
  .name, .address { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .name { font-size: 12px; font-weight: 500; line-height: 16px; }
  .address { font-size: 10.5px; line-height: 14px; color: var(--text-2); }

  .menu {
    position: fixed; z-index: 100;
    max-height: 60vh; overflow-y: auto; padding: 4px;
    display: flex; flex-direction: column; gap: 1px;
    background: var(--surface-2); border: 1px solid var(--border-2);
    border-radius: var(--radius); box-shadow: var(--shadow);
  }
  .item {
    display: flex; align-items: center; gap: 9px; flex-shrink: 0;
    padding: 5px 8px; border-radius: var(--radius-sm);
  }
  .item:hover, .item:focus-visible { background: rgba(255, 255, 255, 0.06); }
  .item .icon { color: var(--text-2); }
  .item[aria-checked='true'] { background: var(--accent-dim); }
  .item[aria-checked='true'] .icon { color: var(--accent-2); }
  .item[aria-checked='true'] .address { color: rgba(255, 255, 255, 0.64); }
  .check { width: 13px; height: 13px; color: var(--accent-2); }
  .line { height: 1px; margin: 3px 4px; background: var(--border-2); flex-shrink: 0; }
</style>
