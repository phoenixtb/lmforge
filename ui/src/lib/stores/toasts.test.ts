import { get } from 'svelte/store';
import { afterEach, expect, it, vi } from 'vitest';
import { dismiss, toast, toasts } from './toasts';

afterEach(() => vi.unstubAllGlobals());

it('shows toasts on a plain http page, where crypto.randomUUID does not exist', () => {
  vi.stubGlobal('crypto', {});
  toast.success('one');
  toast.error('two');
  expect(get(toasts).map((t) => t.message)).toEqual(['one', 'two']);
  dismiss(get(toasts)[0].id);
  expect(get(toasts).map((t) => t.message)).toEqual(['two']);
});
