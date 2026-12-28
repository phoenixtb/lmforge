<script lang="ts">
  /**
   * Desktop app only: names the engine in use, and opens a menu to use or manage others.
   * Another choice loads the page again.
   */
  import { tick } from 'svelte';
  import { goto } from '$app/navigation';
  import { resolve } from '$app/paths';
  import { switchTo, type Overview } from '$lib/connections';
  import { toast } from '$lib/stores/toasts';

  let { connections }: { connections: Overview } = $props();
  const MENU_WIDTH = 240;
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
    const left = Math.max(box.left + Math.min(0, (box.width - MENU_WIDTH) / 2), 8);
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
  <span class="tile">
    <svg viewBox="0 0 24 24" aria-hidden="true">
      {#if address === connections.local}
        <path d="M4 5h16v11H4zM12 16v4M8.5 20h7" />
      {:else}
        <path d="M4 4.5h16v6H4zM4 13.5h16v6H4zM7.5 7.5h.01M7.5 16.5h.01M12 7.5h4.5M12 16.5h4.5" />
      {/if}
    </svg>
  </span>
{/snippet}

<button
  type="button"
  class="trigger"
  bind:this={trigger}
  aria-haspopup="menu"
  aria-expanded={open}
  title="Change engine"
  disabled={switching}
  onclick={() => (open ? close() : show())}
>
  {@render icon(connections.active.address)}
  <span class="text">
    <span class="name"><span class="spoken">Engine: </span>{connections.active.name}</span>
    <span class="detail">{connections.active.address === connections.local ? 'Local engine' : 'Remote engine'}</span>
  </span>
  <svg class="chevrons" viewBox="0 0 24 24" aria-hidden="true"><path d="M8 9.5l4-4 4 4M8 14.5l4 4 4-4" /></svg>
</button>

{#if open}
  <div class="menu" role="menu" tabindex="-1" aria-label="Engine" style={place} bind:this={menu} onkeydown={move}>
    {#each connections.all as { name, address } (address)}
      {@const active = address === connections.active.address}
      <button type="button" class="item" role="menuitemradio" aria-checked={active} tabindex="-1" onclick={() => choose(address)}>
        {@render icon(address)}
        <span class="text">
          <span class="name">{name}</span>
          <span class="detail address">{address.replace('http://', '')}</span>
        </span>
        {#if active}<svg class="check" viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12.5l4.5 4.5L19 7.5" /></svg>{/if}
      </button>
    {/each}
    <button type="button" class="item manage" role="menuitem" tabindex="-1" onclick={manage}>
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 8h9M19 8h1M4 16h1M11 16h9" /><circle cx="16" cy="8" r="2.5" /><circle cx="8" cy="16" r="2.5" /></svg>
      Manage engines…
    </button>
  </div>
{/if}

<style>
  button { font-family: inherit; text-align: left; color: var(--text); cursor: pointer; }
  button:focus-visible { outline: 2px solid var(--accent-2); outline-offset: 1px; }
  svg { fill: none; stroke: currentColor; stroke-width: 2; stroke-linecap: round; stroke-linejoin: round; flex-shrink: 0; }

  /* The brand colour, stronger towards the icon. */
  .trigger {
    display: flex; align-items: center; gap: 7px;
    width: 100%; max-width: 240px; padding: 6px 4px 6px 5px; /* "This computer" just fits the sidebar */
    background: linear-gradient(100deg, hsla(252, 87%, 67%, 0.30), hsla(252, 87%, 67%, 0.10));
    border: 1px solid hsla(252, 87%, 67%, 0.38); border-radius: var(--radius-lg);
    transition: border-color 120ms ease, box-shadow 120ms ease;
  }
  .trigger:hover:not(:disabled), .trigger[aria-expanded='true'] {
    border-color: var(--accent); box-shadow: 0 0 0 3px var(--accent-dim);
  }
  .trigger:disabled { opacity: 0.5; cursor: default; }
  .chevrons { width: 11px; height: 11px; margin-left: -4px; color: var(--accent-2); }

  .tile {
    display: flex; align-items: center; justify-content: center; flex-shrink: 0;
    width: 25px; height: 25px; border-radius: 7px;
    background: var(--accent-dim); color: var(--accent-2);
  }
  .tile svg { width: 15px; height: 15px; stroke-width: 1.75; }
  .trigger .tile, .item[aria-checked='true'] .tile {
    background: linear-gradient(150deg, hsl(252, 90%, 70%), hsl(252, 70%, 54%)); color: #fff;
  }

  .spoken { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); }
  .text { flex: 1; min-width: 0; display: flex; flex-direction: column; }
  .name, .detail { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .name { font-size: 12px; font-weight: 600; line-height: 15px; }
  .detail { font-size: 10px; line-height: 13px; color: rgba(255, 255, 255, 0.62); }

  .menu {
    position: fixed; z-index: 100;
    max-height: 60vh; overflow-y: auto; padding: 5px;
    display: flex; flex-direction: column; gap: 2px;
    /* The tint lies on a solid colour, so that nothing shines through. */
    background: linear-gradient(170deg, hsla(252, 87%, 67%, 0.13), hsla(252, 87%, 67%, 0.04)), var(--surface-2);
    border: 1px solid hsla(252, 87%, 67%, 0.38);
    border-radius: 12px; box-shadow: var(--shadow-lg);
  }
  .item {
    display: flex; align-items: center; gap: 9px; flex-shrink: 0;
    padding: 6px 8px 6px 6px; background: none; border: none; border-radius: var(--radius);
    font-size: 12px;
  }
  .item:hover, .item:focus-visible { background: rgba(255, 255, 255, 0.07); }
  .item[aria-checked='true'] { background: var(--accent-dim); }
  .check { width: 14px; height: 14px; color: var(--accent-2); }
  .manage {
    justify-content: center; gap: 7px; margin-top: 3px; padding: 7px 8px;
    color: var(--accent-2); font-weight: 500;
    border-top: 1px solid var(--border-2); border-radius: 0 0 var(--radius) var(--radius);
  }
  .manage svg { width: 14px; height: 14px; }
</style>
