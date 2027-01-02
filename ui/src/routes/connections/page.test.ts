import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { render, screen, within } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import ConnectionSwitcher from '#lib/components/ConnectionSwitcher.svelte';
import { setDesktopEngine } from '#lib/connection.ts';
import type { Overview, Probe } from '#lib/connections.ts';
import Page from './+page.svelte';

const LOCAL = { name: 'This computer', address: 'http://127.0.0.1:11430' };
const GPU = { name: 'gpu box', address: 'http://gpu:11430' };
const NAS = { name: 'nas', address: 'http://nas:11430' };

let calls: [string, unknown][];
let probe: Probe | Promise<Probe>;
let failure: string | null;
let found: { name: string; address: string }[];
const assign = vi.fn();
const user = userEvent.setup();

const overview = (active = GPU): Overview => ({
  local: LOCAL.address, active, all: [LOCAL, GPU, NAS], has_key: true, problem: null,
});
const show = (connections: Overview | null = overview()) => render(Page, { data: { connections } });
const entry = (name: string) => within(screen.getByRole('listitem', { name }));
const click = (name: string, scope: Pick<typeof screen, 'getByRole'> = screen) =>
  user.click(scope.getByRole('button', { name }));

beforeEach(() => {
  calls = [];
  failure = null;
  found = [];
  probe = { result: 'manages', version: '0.3.1' };
  assign.mockReset();
  vi.stubGlobal('location', { origin: 'tauri://localhost', assign });
  setDesktopEngine({ ...GPU, local: false });
  mockIPC((command, args) => {
    if (command === 'plugin:app|version') return '0.3.1';
    calls.push([command, args]);
    if (failure) throw failure;
    if (command === 'test_connection') return probe;
    if (command === 'find_engines') return found;
    if (command === 'save_key') return { only_until_closed: null };
    if (command === 'save_connection') {
      const { name, address } = args as { name: string; address: string };
      return { name, address: `http://${address.replace('http://', '')}` };
    }
  });
});
afterEach(() => {
  clearMocks();
  vi.unstubAllGlobals();
});

it('offers for each engine what makes sense', () => {
  show();
  const buttons = (name: string) => entry(name).getAllByRole('button').map((b) => b.textContent?.trim());
  expect(buttons('This computer')).toEqual(['Use', 'Test']);
  expect(buttons('gpu box')).toEqual(['Test', 'Edit', 'Remove']);
  expect(buttons('nas')).toEqual(['Use', 'Test', 'Edit', 'Remove']);
  expect(entry('gpu box').getByText('In use')).toBeInTheDocument();
});

it('tests with the saved key and says what came of it', async () => {
  probe = { result: 'key_refused' };
  show();
  await click('Test', entry('nas'));
  expect(calls).toEqual([['test_connection', { address: NAS.address, key: null, certificate: null }]]);
  expect(entry('nas').getByRole('status')).toHaveTextContent('did not accept the key');
});

it('adds an engine and hands its key over apart from the address', async () => {
  show();
  await click('Add an engine…');
  await user.type(screen.getByLabelText('Address'), 'new:11430');
  await user.type(screen.getByLabelText('Key'), 's3cret');
  await click('Test connection');
  expect(calls.pop()).toEqual(['test_connection', { address: 'new:11430', key: 's3cret', certificate: null }]);
  await click('Save');
  expect(calls).toEqual([
    ['save_connection', { previous: null, name: '', address: 'new:11430', certificate: null }],
    ['save_key', { address: 'http://new:11430', key: 's3cret' }],
  ]);
  expect(screen.queryByLabelText('Address')).not.toBeInTheDocument();
  expect(assign).not.toHaveBeenCalled();
});

it('keeps the form and says why when an engine cannot be saved', async () => {
  show();
  await click('Add an engine…');
  await user.type(screen.getByLabelText('Address'), 'nas');
  failure = '"nas" already has this address.';
  await click('Save');
  expect(await screen.findByText(failure)).toBeInTheDocument();
  expect(screen.getByLabelText('Address')).toHaveValue('nas');
});

it('never shows a saved key, and keeps it when only the name changes', async () => {
  show();
  await click('Edit', entry('gpu box'));
  expect(screen.getByLabelText('Key')).toHaveValue('');
  await user.type(screen.getByLabelText('Name'), ' 2');
  await click('Save');
  expect(calls).toEqual([['save_connection', { previous: GPU.address, name: 'gpu box 2', address: GPU.address, certificate: null }]]);
  expect(assign).not.toHaveBeenCalled();
});

it('trusts a certificate only after the user compared its fingerprint', async () => {
  probe = { result: 'certificate_refused', reason: 'UnknownIssuer', fingerprint: 'AB:CD' };
  show();
  await click('Add an engine…');
  await user.type(screen.getByLabelText('Address'), 'https://new:11443');
  await click('Test connection');
  expect(screen.getByText('AB:CD')).toBeInTheDocument();
  expect(screen.getByText('lmforge tls')).toBeInTheDocument();

  probe = { result: 'manages', version: '0.3.1' };
  await click('Trust this certificate');
  const trusted = { address: 'https://new:11443', key: null, certificate: 'AB:CD' };
  expect(calls.at(-1)).toEqual(['test_connection', trusted]);
  expect(screen.queryByText('AB:CD')).not.toBeInTheDocument();

  await user.type(screen.getByLabelText('Address'), '1');
  await click('Save');
  expect(calls.at(-1)).toEqual([
    'save_connection',
    { previous: null, name: '', address: 'https://new:114431', certificate: null },
  ]);
});

it('offers nothing to trust while a test runs, and drops its result when the address has changed', async () => {
  const refused: Probe = { result: 'certificate_refused', reason: 'UnknownIssuer', fingerprint: 'AB:CD' };
  const secure = { name: 'secure', address: 'https://secure:11443' };
  probe = refused;
  show({ ...overview(), all: [LOCAL, GPU, secure] });
  await click('Test', entry('secure'));
  await click('Add an engine…');
  await user.type(screen.getByLabelText('Address'), 'https://new:11443');
  await click('Test connection');
  expect(screen.getAllByRole('button', { name: 'Trust this certificate' })).toHaveLength(2);

  const slow = Promise.withResolvers<Probe>();
  probe = slow.promise;
  await click('Test', entry('secure'));
  await click('Test connection');
  expect(screen.queryByRole('button', { name: 'Trust this certificate' })).not.toBeInTheDocument();
  await user.type(screen.getByLabelText('Address'), '1');
  slow.resolve(refused);
  expect(await entry('secure').findByText('AB:CD')).toBeInTheDocument();
  expect(screen.getAllByText('AB:CD')).toHaveLength(1);
  expect(screen.getByRole('button', { name: 'Test connection' })).toBeEnabled();
});

it('fills in an engine found on the network, and offers no known one', async () => {
  probe = { result: 'certificate_refused', reason: 'UnknownIssuer', fingerprint: 'AB:CD' };
  const workshop = { name: 'workshop', address: 'https://192.168.1.30:11443' };
  found = [workshop, GPU];
  show();
  await click('Add an engine…');
  await click('Find engines on this network');
  expect(screen.queryByRole('button', { name: /gpu box http/ })).not.toBeInTheDocument();
  await user.click(screen.getByRole('button', { name: /workshop/ }));
  expect(screen.getByLabelText('Address')).toHaveValue(workshop.address);
  expect(screen.getByLabelText('Name')).toHaveValue(workshop.name);
  expect(screen.getByText('AB:CD')).toBeInTheDocument();
});

it('names the firewall when a found engine does not answer, but not for an address the user typed', async () => {
  probe = { result: 'unreachable', reason: 'timed out' };
  found = [{ name: 'workshop', address: 'http://192.168.1.30:11430' }];
  show();
  await click('Add an engine…');
  await click('Find engines on this network');
  await user.click(screen.getByRole('button', { name: /workshop/ }));
  expect(screen.getByText(/firewall/)).toBeInTheDocument();
  await user.type(screen.getByLabelText('Address'), '1');
  await click('Test connection');
  expect(screen.queryByText(/firewall/)).not.toBeInTheDocument();
  expect(screen.getByText(/Nothing answers at this address/)).toBeInTheDocument();
});

it('says what to do when no engine is found', async () => {
  found = [];
  show();
  await click('Add an engine…');
  await click('Find engines on this network');
  expect(screen.getByText(/Enter the address instead/)).toBeInTheDocument();
});

it('warns when the certificate is not the trusted one any more', async () => {
  const secure = { name: 'secure', address: 'https://secure:11443', certificate: 'AB:CD' };
  probe = { result: 'certificate_refused', reason: 'not the one', fingerprint: 'EF:01' };
  show({ ...overview(), all: [LOCAL, GPU, secure] });
  await click('Test', entry('secure'));
  expect(entry('secure').getByText(/not the certificate you trusted before/)).toBeInTheDocument();
  await click('Trust this certificate', entry('secure'));
  expect(calls).toContainEqual([
    'save_connection',
    { previous: secure.address, name: 'secure', address: secure.address, certificate: 'EF:01' },
  ]);
});

it('starts over when the engine in use gets another address or is removed', async () => {
  show();
  await click('Edit', entry('gpu box'));
  await user.type(screen.getByLabelText('Address'), '1');
  await click('Save');
  expect(assign).toHaveBeenCalledTimes(1);
  await click('Remove', entry('gpu box'));
  expect(calls.map(([command]) => command)).not.toContain('remove_connection');
  await click('Remove', within(screen.getByRole('dialog')));
  expect(calls.at(-1)).toEqual(['remove_connection', { address: GPU.address }]);
  expect(assign).toHaveBeenCalledTimes(2);
});

it('shows a damaged list, and explains itself in a browser', () => {
  const { unmount } = show({ ...overview(), problem: 'The list of connections was damaged.' });
  expect(screen.getByRole('alert')).toHaveTextContent('damaged');
  unmount();
  show(null);
  expect(screen.getByText(/belongs to the desktop app/)).toBeInTheDocument();
});

it('switches in the sidebar, and stays when that fails', async () => {
  render(ConnectionSwitcher, { connections: overview() });
  const pick = async (name: RegExp) => {
    await user.click(screen.getByRole('button', { name: /^Engine: ?gpu box/ }));
    await user.click(screen.getByRole('menuitemradio', { name }));
  };
  await pick(/gpu box/);
  expect(calls).toEqual([]);
  failure = 'cannot save';
  await pick(/nas/);
  expect(screen.getByRole('button', { name: /^Engine: ?gpu box/ })).toBeEnabled();
  expect(assign).not.toHaveBeenCalled();
  failure = null;
  await pick(/nas/);
  expect(calls.at(-1)).toEqual(['use_connection', { address: NAS.address }]);
  expect(assign).toHaveBeenCalledWith('/');
});

it('opens the engine menu on the one in use and works without a mouse', async () => {
  render(ConnectionSwitcher, { connections: overview() });
  const button = screen.getByRole('button', { name: /^Engine: ?gpu box/ });
  await user.click(screen.getByRole('button', { name: /^Engine: ?gpu box/ }));
  expect(button).toHaveAttribute('aria-expanded', 'true');
  expect(screen.getByRole('menuitemradio', { checked: true })).toHaveTextContent('gpu box');
  expect(screen.getByRole('menuitemradio', { checked: true })).toHaveFocus();
  await user.keyboard('{ArrowDown}');
  expect(screen.getByRole('menuitemradio', { name: /nas/ })).toHaveFocus();
  await user.keyboard('{ArrowDown}');
  expect(screen.getByRole('menuitem', { name: 'Manage engines…' })).toHaveFocus();
  await user.keyboard('{ArrowDown}');
  expect(screen.getByRole('menuitemradio', { name: /This computer/ })).toHaveFocus();
  await user.keyboard('{Escape}');
  expect(screen.queryByRole('menu')).not.toBeInTheDocument();
  expect(button).toHaveFocus();
  await user.click(screen.getByRole('button', { name: /^Engine: ?gpu box/ }));
  await user.click(document.body);
  expect(screen.queryByRole('menu')).not.toBeInTheDocument();
});

it('tells an engine on this computer from one on another machine', () => {
  const { unmount } = render(ConnectionSwitcher, { connections: overview() });
  expect(screen.getByText('remote')).toBeInTheDocument();
  unmount();
  render(ConnectionSwitcher, { connections: overview(LOCAL) });
  expect(screen.getByText('local')).toBeInTheDocument();
});
