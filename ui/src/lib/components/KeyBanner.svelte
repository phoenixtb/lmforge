<script lang="ts">
  /** Says that something on the page could not load without the key, and offers to enter it. */
  import { askForKey, keyNeeded } from '#lib/auth.ts';
</script>

{#if $keyNeeded}
  <div class="key-banner" role="status">
    <span>This engine needs a key to show everything here.</span>
    <button type="button" class="btn btn--primary btn--sm" onclick={() => void askForKey($keyNeeded ?? 'use')}>Enter key</button>
  </div>
{/if}

<style>
  .key-banner {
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
  /* White on the plain accent misses the 4.5:1 contrast for small text. */
  .btn--primary { background: color-mix(in srgb, var(--accent) 82%, black); }
</style>
