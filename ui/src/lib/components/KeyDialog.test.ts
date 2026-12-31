import { fireEvent, render, screen } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { tick } from 'svelte';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { askForKey, currentKey, setKey } from '#lib/auth.ts';
import KeyDialog from './KeyDialog.svelte';

const KEY = 's3cret';
const ADMIN_KEY = 's3cret-admin';
let configured: { api_key_set: boolean; admin_key_set: boolean };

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
  configured = { api_key_set: true, admin_key_set: false };
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init?: RequestInit) => {
      if (url.endsWith('/lf/config')) return Response.json({ api_key: null, admin_key: null, ...configured });
      const key = new Headers(init?.headers).get('Authorization')?.replace('Bearer ', '');
      if (configured.admin_key_set && key === KEY)
        return Response.json({ error: { message: '', code: 'admin_key_required' } }, { status: 403 });
      const ok = key === (configured.admin_key_set ? ADMIN_KEY : KEY);
      return Response.json({}, { status: ok ? 200 : 401 });
    }),
  );
});

describe('KeyDialog', () => {
  it('accepts the key with Enter and forgets what was typed', async () => {
    render(KeyDialog);
    const answer = askForKey('manage');
    await tick();
    expect(screen.getByRole('dialog', { name: 'API key needed' })).toBeInTheDocument();
    await userEvent.type(screen.getByLabelText('API key'), `${KEY}{Enter}`);
    expect(await answer).toBe(true);
    expect(currentKey()).toBe(KEY);
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(screen.getByLabelText('API key')).toHaveValue('');
  });

  it('says that a key is wrong and stays open', async () => {
    render(KeyDialog);
    void askForKey('manage');
    await tick();
    await userEvent.type(screen.getByLabelText('API key'), 'nope{Enter}');
    expect(await screen.findByText('The engine did not accept this key.')).toHaveAttribute('role', 'alert');
    expect(screen.getByLabelText('API key')).toBeInvalid();
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    expect(currentKey()).toBe('');
  });

  it('answers no when it is cancelled', async () => {
    render(KeyDialog);
    const answer = askForKey('manage');
    await tick();
    await userEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(await answer).toBe(false);
    expect(currentKey()).toBe('');
  });

  it('asks for the admin key by name and does not settle for the API key', async () => {
    configured.admin_key_set = true;
    render(KeyDialog);
    const answer = askForKey('manage');
    expect(await screen.findByRole('dialog', { name: 'Admin key needed' })).toHaveTextContent('It is admin_key in');
    await userEvent.type(screen.getByLabelText('Admin key'), `${KEY}{Enter}`);
    expect(await screen.findByText(/This is the API key/)).toHaveAttribute('role', 'alert');
    expect(currentKey()).toBe('');
    await userEvent.clear(screen.getByLabelText('Admin key'));
    await userEvent.type(screen.getByLabelText('Admin key'), `${ADMIN_KEY}{Enter}`);
    expect(await answer).toBe(true);
    expect(currentKey()).toBe(ADMIN_KEY);
  });

  it('takes the API key when that is all that is needed', async () => {
    configured.admin_key_set = true;
    render(KeyDialog);
    const answer = askForKey('use');
    await tick();
    await userEvent.type(screen.getByLabelText('API key'), `${KEY}{Enter}`);
    expect(await answer).toBe(true);
    expect(currentKey()).toBe(KEY);
  });

  it('says that the key in use is not enough', async () => {
    configured.admin_key_set = true;
    setKey(KEY);
    render(KeyDialog);
    void askForKey('manage');
    expect(await screen.findByText(/The key you entered can run models, but not manage/)).toBeInTheDocument();
  });

  it('explains how to set a key when the engine has none', async () => {
    configured.api_key_set = false;
    render(KeyDialog);
    const answer = askForKey('manage');
    expect(await screen.findByText(/has no API key/)).toBeInTheDocument();
    expect(screen.queryByLabelText('API key')).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole('button', { name: 'Close' }));
    expect(await answer).toBe(false);
  });

  it('keeps its key presses away from dialogs behind it', async () => {
    const behind = vi.fn();
    window.addEventListener('keydown', behind);
    render(KeyDialog);
    void askForKey('manage');
    await tick();
    await fireEvent.keyDown(screen.getByLabelText('API key'), { key: 'Enter' });
    expect(behind).not.toHaveBeenCalled();
    window.removeEventListener('keydown', behind);
  });
});
