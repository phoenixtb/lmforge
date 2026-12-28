<script lang="ts">
  /**
   * Desktop app only: names the engine in use, and opens a menu to use or manage others.
   * Another choice loads the page again.
   */
  import { tick, type Snippet } from 'svelte';
  import { goto } from '$app/navigation';
  import { resolve } from '$app/paths';
  import { switchTo, type Overview } from '$lib/connections';
  import { toast } from '$lib/stores/toasts';

  /** `status` is a second line under the name. With it the button fills its row, for the sidebar. */
  let { connections, status }: { connections: Overview; status?: Snippet } = $props();
  const MENU_WIDTH = 236;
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
    const left = status ? box.left : box.left + box.width / 2 - MENU_WIDTH / 2;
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

<button
  type="button"
  class="trigger"
  class:row={status}
  bind:this={trigger}
  aria-haspopup="menu"
  aria-expanded={open}
  title="Change engine"
  disabled={switching}
  onclick={() => (open ? close() : show())}
>
  <span class="text">
    <span class="name"><span class="spoken">Engine: </span>{connections.active.name}</span>
    {#if status}<span class="status">{@render status()}</span>{/if}
  </span>
  <svg class="chevrons" viewBox="0 0 24 24" aria-hidden="true"><path d="M8 9.5l4-4 4 4M8 14.5l4 4 4-4" /></svg>
</button>

{#if open}
  <div class="menu" role="menu" tabindex="-1" aria-label="Engine" style={place} bind:this={menu} onkeydown={move}>
    {#each connections.all as { name, address } (address)}
      {@const active = address === connections.active.address}
      <button type="button" class="item" role="menuitemradio" aria-checked={active} tabindex="-1" onclick={() => choose(address)}>
        <svg class="check" viewBox="0 0 24 24" aria-hidden="true">{#if active}<path d="M5 12.5l4.5 4.5L19 7.5" />{/if}</svg>
        <span class="text">
          <span class="name">{name}</span>
          <span class="address">{address.replace('http://', '')}</span>
        </span>
      </button>
    {/each}
    <div class="line" role="separator"></div>
    <button type="button" class="item" role="menuitem" tabindex="-1" onclick={manage}>
      <svg class="check" viewBox="0 0 24 24" aria-hidden="true"><path d="M4 8h9M19 8h1M4 16h1M11 16h9" /><circle cx="16" cy="8" r="2.5" /><circle cx="8" cy="16" r="2.5" /></svg>
      <span class="name">Manage engines…</span>
    </button>
  </div>
{/if}

<style>
  button { font-family: inherit; text-align: left; color: var(--text); cursor: pointer; border: none; }
  button:focus-visible { outline: 2px solid var(--accent); outline-offset: -1px; }
  svg { fill: none; stroke: currentColor; stroke-width: 2; stroke-linecap: round; stroke-linejoin: round; flex-shrink: 0; }

  .trigger {
    display: flex; align-items: center; gap: 6px;
    max-width: 260px; min-width: 0; padding: 6px 8px 6px 12px;
    background: var(--surface-3); border-radius: var(--radius);
    transition: background 110ms ease;
  }
  .trigger.row { flex: 1; gap: 3px; padding: 5px 5px 5px 8px; background: none; border-radius: var(--radius-sm); }
  .trigger:hover:not(:disabled), .trigger[aria-expanded='true'] { background: rgba(255, 255, 255, 0.08); }
  .trigger:disabled { opacity: 0.5; cursor: default; }
  .chevrons { width: 12px; height: 12px; color: var(--text-2); }

  .spoken { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); }
  .text { flex: 1; min-width: 0; display: flex; flex-direction: column; }
  .name, .address { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .name { font-size: 12px; font-weight: 500; line-height: 16px; }
  .address { font-size: 10.5px; line-height: 14px; color: var(--text-2); }
  .status { display: flex; align-items: center; gap: 5px; min-width: 0; line-height: 15px; }

  .menu {
    position: fixed; z-index: 100;
    max-height: 60vh; overflow-y: auto; padding: 4px;
    display: flex; flex-direction: column; gap: 1px;
    background: var(--surface-2); border: 1px solid var(--border-2);
    border-radius: var(--radius-lg); box-shadow: var(--shadow-lg);
  }
  .item {
    display: flex; align-items: center; gap: 8px; flex-shrink: 0;
    padding: 6px 8px; background: none; border-radius: var(--radius-sm);
  }
  .item:hover, .item:focus-visible { background: rgba(255, 255, 255, 0.08); }
  .check { width: 14px; height: 14px; color: var(--text-2); }
  .item[aria-checked='true'] .check { color: var(--accent-2); }
  .line { height: 1px; margin: 3px 8px; background: var(--border-2); flex-shrink: 0; }
</style>
