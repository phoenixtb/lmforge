import { render, screen } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { tick } from 'svelte';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { listModels, streamChat, type DeltaKind, type ModelEntry } from '#lib/api.ts';
import Page from './+page.svelte';

vi.mock(import('#lib/api.ts'), async (original) => ({
  ...(await original()),
  listModels: vi.fn(),
  streamChat: vi.fn(),
}));

const LONG = 500;
const user = userEvent.setup();
const capabilities = { chat: true, embeddings: false, thinking: true, reranking: false, vision: false };
let send: (text: string, kind: DeltaKind) => Promise<void>;
let finish: () => void;

beforeEach(() => {
  vi.spyOn(Element.prototype, 'scrollHeight', 'get').mockReturnValue(LONG);
  vi.mocked(listModels).mockResolvedValue({ schema_version: 2, models: [{ id: 'small:1b', capabilities } as ModelEntry] });
  vi.mocked(streamChat).mockImplementation((_model, _messages, _options, onDelta) => {
    send = async (text, kind) => { onDelta(text, kind); await tick(); };
    return new Promise((resolve) => {
      finish = () => resolve({ finishReason: 'stop', contentChars: 1, reasoningChars: 1 });
    });
  });
});
afterEach(() => vi.restoreAllMocks());

async function ask() {
  render(Page);
  await screen.findByRole('option', { name: 'small:1b' });
  await user.type(screen.getByPlaceholderText(/^Message/), 'Hi{Enter}');
  await send('First thought. ', 'reasoning');
  return screen.getByText(/First thought/);
}

it('follows the thinking, and leaves it where the user scrolled while the answer comes in', async () => {
  const panel = await ask();
  expect(panel.scrollTop).toBe(LONG);
  panel.scrollTop = 10;
  await send('Second thought.', 'reasoning');
  expect(panel.textContent).toBe('First thought. Second thought.');
  expect(panel.scrollTop).toBe(LONG);

  panel.scrollTop = 10;
  await send('The answer', 'content');
  expect(screen.getByText('The answer')).toBeTruthy();
  expect(panel.scrollTop).toBe(10);
  finish();
});
