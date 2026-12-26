import { fireEvent, render, screen } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { tick } from 'svelte';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { apiKey, askForKey, setKey } from '$lib/auth';
import KeyDialog from './KeyDialog.svelte';

const KEY = 's3cret';
let keyConfigured: boolean;

beforeEach(() => {
  // jsdom has <dialog> but not its methods.
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true;
  };
  HTMLDialogElement.prototype.close = function () {
    this.open = false;
    this.dispatchEvent(new Event('close'));
  };
  setKey('');
  keyConfigured = true;
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init?: RequestInit) => {
      if (url.endsWith('/lf/config')) return Response.json({ api_key: null, api_key_set: keyConfigured });
      const ok = new Headers(init?.headers).get('Authorization') === `Bearer ${KEY}`;
      return Response.json({}, { status: ok ? 200 : 401 });
    }),
  );
});

describe('KeyDialog', () => {
  it('accepts the key with Enter and forgets what was typed', async () => {
    render(KeyDialog);
    const answer = askForKey();
    await tick();
    expect(screen.getByRole('dialog', { name: 'API key needed' })).toBeInTheDocument();
    await userEvent.type(screen.getByLabelText('API key'), `${KEY}{Enter}`);
    expect(await answer).toBe(true);
    expect(apiKey()).toBe(KEY);
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(screen.getByLabelText('API key')).toHaveValue('');
  });

  it('says that a key is wrong and stays open', async () => {
    render(KeyDialog);
    void askForKey();
    await tick();
    await userEvent.type(screen.getByLabelText('API key'), 'nope{Enter}');
    expect(await screen.findByText('The engine did not accept this key.')).toHaveAttribute('role', 'alert');
    expect(screen.getByLabelText('API key')).toBeInvalid();
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    expect(apiKey()).toBe('');
  });

  it('answers no when it is cancelled', async () => {
    render(KeyDialog);
    const answer = askForKey();
    await tick();
    await userEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(await answer).toBe(false);
    expect(apiKey()).toBe('');
  });

  it('explains how to set a key when the engine has none', async () => {
    keyConfigured = false;
    render(KeyDialog);
    const answer = askForKey();
    expect(await screen.findByText(/has no API key/)).toBeInTheDocument();
    expect(screen.queryByLabelText('API key')).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole('button', { name: 'Close' }));
    expect(await answer).toBe(false);
  });

  it('keeps its key presses away from dialogs behind it', async () => {
    const behind = vi.fn();
    window.addEventListener('keydown', behind);
    render(KeyDialog);
    void askForKey();
    await tick();
    await fireEvent.keyDown(screen.getByLabelText('API key'), { key: 'Enter' });
    expect(behind).not.toHaveBeenCalled();
    window.removeEventListener('keydown', behind);
  });
});
