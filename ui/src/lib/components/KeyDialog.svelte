<script lang="ts">
  /**
   * Asks for the daemon's API key. Mounted once, in the layout; requests open it
   * through `askForKey()`. A key is checked before it is accepted, so the
   * request that needed it is not sent with a wrong one.
   */
  import { onMount } from 'svelte';
  import { registerPrompt, setKey } from '$lib/auth';
  import { engineAddress } from '$lib/connection';
  import { hasKeyConfigured, isKeyAccepted } from '$lib/http';

  let dialog: HTMLDialogElement;
  let value = $state('');
  let error = $state('');
  let checking = $state(false);
  /** False: the daemon has no key, so nothing typed here can work. Null: it does not say. */
  let configured = $state<boolean | null>(null);
  let answer: ((entered: boolean) => void) | null = null;

  function ask(): Promise<boolean> {
    error = '';
    configured = null;
    dialog.showModal();
    void hasKeyConfigured().then((has) => (configured = has));
    return new Promise((resolve) => (answer = resolve));
  }

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    const key = value.trim();
    if (!key || checking) return;
    const waiting = answer;
    checking = true;
    error = '';
    try {
      const accepted = await isKeyAccepted(key);
      if (answer !== waiting) return; // cancelled meanwhile
      if (accepted) {
        setKey(key);
        answer?.(true);
        answer = null;
        dialog.close();
      } else {
        error = 'The engine did not accept this key.';
      }
    } catch (e) {
      error = `The key could not be checked: ${e instanceof Error ? e.message : e}`;
    } finally {
      checking = false;
    }
  }

  /** Runs for Cancel and Escape too. */
  function closed() {
    value = '';
    answer?.(false);
    answer = null;
  }

  onMount(() => {
    const unregister = registerPrompt(ask);
    return () => {
      unregister();
      answer?.(false); // nobody can answer any more
    };
  });
</script>

<!-- Keys pressed here must not reach a page or dialog behind this one that listens on the window. -->
<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<dialog
  bind:this={dialog}
  class="key-dialog"
  aria-labelledby="key-dialog-title"
  aria-describedby="key-dialog-text"
  onclose={closed}
  onkeydown={(e) => e.stopPropagation()}
>
  <form onsubmit={submit}>
    <h2 id="key-dialog-title">API key needed</h2>
    {#if configured === false}
      <div id="key-dialog-text">
        <p>
          The engine at <strong>{engineAddress()}</strong> has no API key, so it can only be managed from the
          machine it runs on.
        </p>
        <p>
          To manage it from here, set <code>api_key</code> in <code>config.toml</code> on that machine, restart
          LMForge there, and try again.
        </p>
      </div>
      <div class="actions">
        <button type="button" class="btn btn--primary btn--sm" onclick={() => dialog.close()}>Close</button>
      </div>
    {:else}
      <p id="key-dialog-text">
        The engine at <strong>{engineAddress()}</strong> needs its key for this. It is
        <code>api_key</code> in <code>config.toml</code> on that machine, and is kept only until this page is
        closed or reloaded.
      </p>
      <label for="key-dialog-input">API key</label>
      <!-- svelte-ignore a11y_autofocus -->
      <input
        id="key-dialog-input"
        type="password"
        autocomplete="off"
        spellcheck="false"
        autofocus
        required
        bind:value
        aria-invalid={error !== ''}
        aria-describedby={error ? 'key-dialog-error' : undefined}
      />
      <p id="key-dialog-error" class="error" role="alert">{error}</p>
      <div class="actions">
        <button type="button" class="btn btn--ghost btn--sm" onclick={() => dialog.close()}>Cancel</button>
        <button type="submit" class="btn btn--primary btn--sm" disabled={checking}>
          {checking ? 'Checking…' : 'Use key'}
        </button>
      </div>
    {/if}
  </form>
</dialog>

<style>
  .key-dialog {
    width: 90%;
    max-width: 420px;
    padding: 20px 22px;
    background: var(--surface-2);
    color: var(--text);
    border: 1px solid var(--border-2);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-lg, 0 20px 60px rgba(0, 0, 0, 0.5));
  }
  .key-dialog::backdrop { background: rgba(0, 0, 0, 0.55); }

  form { display: flex; flex-direction: column; gap: 10px; }
  h2 { font-size: 14px; font-weight: 600; margin: 0; }
  p { font-size: 12.5px; line-height: 1.55; margin: 0; }
  div > p + p { margin-top: 8px; }
  code { font-family: var(--font-mono); font-size: 11.5px; }
  label { font-size: 12px; font-weight: 600; }
  input {
    padding: 7px 10px;
    font: inherit;
    font-size: 13px;
    color: var(--text);
    background: var(--surface);
    border: 1px solid var(--border-2);
    border-radius: var(--radius-sm);
  }
  input[aria-invalid='true'] { border-color: var(--danger); }
  .error { color: color-mix(in srgb, var(--danger) 75%, white); }
  .error:empty { display: none; }
  /* White on the plain accent misses the 4.5:1 contrast for small text. */
  .btn--primary { background: color-mix(in srgb, var(--accent) 82%, black); }
  .actions { display: flex; justify-content: flex-end; gap: 8px; margin-top: 4px; }
</style>
