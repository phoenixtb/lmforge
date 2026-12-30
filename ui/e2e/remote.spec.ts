/** The dashboard opened from another machine: plain http, not localhost, and changes need a key. */
import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { ADMIN_KEY, configFile, DAEMONS, KEY } from './daemons';
import { navItem, PAGES, watch } from './support';

const { remote, locked, keyless, scoped } = DAEMONS;

const dialog = (page: Page) => page.getByRole('dialog', { name: 'API key needed' });
const adminDialog = (page: Page) => page.getByRole('dialog', { name: 'Admin key needed' });
const banner = (page: Page) => page.getByText('This engine needs a key');

const keyField = (page: Page) => page.getByLabel(/^(API|Admin) key$/);

async function enterKey(page: Page, key: string) {
  await keyField(page).fill(key);
  await page.getByRole('button', { name: 'Use key' }).click();
}

async function openCatalogSettings(page: Page, url: string) {
  await page.goto(`${url}/ui/settings`);
  await page.locator('.snav-item', { hasText: 'Catalog' }).click();
}

async function saveCatalogDir(page: Page, dir: string) {
  await page.getByLabel('Catalog directory').fill(dir);
  await page.locator('.setting-actions .btn--primary').click();
}

test('the page is as insecure as one from another machine', async ({ page }) => {
  await page.goto(`${remote.url}/ui/`);
  expect(await page.evaluate(() => [isSecureContext, typeof crypto.randomUUID])).toEqual([false, 'undefined']);
});

test('every page works without a key, except for the logs', async ({ page }) => {
  const problems = await watch(page, remote.url);
  for (const { path, nav } of PAGES) {
    await page.goto(remote.url + path);
    await expect(navItem(page, nav)).toHaveClass(/active/);
    await expect(page.locator('.footer-status')).toHaveText('Ready');
    await expect(banner(page)).toHaveCount(path === '/ui/observability' ? 1 : 0);
  }
  expect(problems).toEqual([`401 ${remote.url}/lf/logs/list`]);
});

test('saving a setting asks for the key, refuses a wrong one, then saves', async ({ page }) => {
  const problems = await watch(page, remote.url);
  await openCatalogSettings(page, remote.url);
  await saveCatalogDir(page, '/tmp/e2e-remote');
  await expect(dialog(page)).toBeVisible();
  await expect(keyField(page)).toBeFocused();
  await enterKey(page, 'wrong');
  await expect(page.getByText('did not accept this key')).toBeVisible();
  await enterKey(page, KEY);
  await expect(dialog(page)).toBeHidden();
  await expect(page.getByText('Catalog directory updated')).toBeVisible();
  await expect(page.getByLabel('Catalog directory')).toHaveValue('/tmp/e2e-remote');
  expect(readFileSync(configFile('remote'), 'utf8')).toContain('catalogs_dir = "/tmp/e2e-remote"');
  expect(problems).toEqual([`401 ${remote.url}/lf/config`, `401 ${remote.url}/lf/logs/list`]);
});

test('cancelling changes nothing and does not ask again by itself', async ({ page }) => {
  const before = readFileSync(configFile('remote'), 'utf8');
  await openCatalogSettings(page, remote.url);
  await saveCatalogDir(page, '/tmp/e2e-cancelled');
  await expect(dialog(page)).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(page.getByText(/Failed to save: .*admin key/)).toBeVisible();
  // Longer than the slowest poll of the page (5 s): none of them may bring it back.
  await page.waitForResponse((r) => r.url().endsWith('/lf/sysinfo'));
  await page.waitForResponse((r) => r.url().endsWith('/lf/sysinfo'));
  await page.waitForResponse((r) => r.url().endsWith('/lf/sysinfo'));
  await expect(dialog(page)).toBeHidden();
  expect(readFileSync(configFile('remote'), 'utf8')).toBe(before);
});

test('the key fills in what was refused, and is gone after a reload', async ({ page }) => {
  const urls: string[] = [];
  page.on('request', (request) => urls.push(request.url()));
  await page.goto(`${locked.url}/ui/observability`);
  await expect(banner(page)).toBeVisible();
  await expect(dialog(page)).toBeHidden();
  await expect(page.locator('.footer-status')).toHaveText('Key needed');
  await page.getByRole('button', { name: 'Enter key' }).click();
  await enterKey(page, KEY);
  await expect(banner(page)).toBeHidden();
  await expect(page.locator('.footer-status')).toHaveText('Ready');
  await expect(page.locator('select').first()).toHaveValue(/.+/);

  const kept = await page.evaluate(() =>
    JSON.stringify([{ ...localStorage }, { ...sessionStorage }, document.cookie, location.href]),
  );
  expect(kept).not.toContain(KEY);
  expect(urls.filter((url) => url.includes(KEY))).toEqual([]);

  await page.reload();
  await expect(banner(page)).toBeVisible();
});

test('the API key opens the page, and a change then asks for the admin key', async ({ page }) => {
  await openCatalogSettings(page, scoped.url);
  await page.getByRole('button', { name: 'Enter key' }).click();
  await enterKey(page, KEY);
  await expect(dialog(page)).toBeHidden();
  await expect(page.locator('.footer-status')).toHaveText('Ready');
  await expect(banner(page)).toBeHidden();

  await saveCatalogDir(page, '/tmp/e2e-scoped');
  await expect(adminDialog(page)).toContainText('can run models, but not manage the engine');
  await enterKey(page, KEY);
  await expect(page.getByText('This is the API key')).toBeVisible();
  expect(readFileSync(configFile('scoped'), 'utf8')).not.toContain('e2e-scoped');
  const { violations } = await new AxeBuilder({ page }).include('.key-dialog').analyze();
  expect(violations.filter((v) => v.impact === 'serious' || v.impact === 'critical')).toEqual([]);

  await enterKey(page, ADMIN_KEY);
  await expect(page.getByText('Catalog directory updated')).toBeVisible();
  const saved = readFileSync(configFile('scoped'), 'utf8');
  expect(saved).toContain('catalogs_dir = "/tmp/e2e-scoped"');
  expect(saved).toContain(`admin_key = "${ADMIN_KEY}"`);
});

test('a memory limit can be set from another machine with the admin key', async ({ page }) => {
  test.skip(process.platform === 'darwin', 'oMLX manages its memory itself');
  await openCatalogSettings(page, scoped.url);
  await page.getByRole('button', { name: 'Enter key' }).click();
  await enterKey(page, KEY);
  await page.locator('.snav-item', { hasText: 'Memory' }).click();
  await page.getByLabel('System memory limit').fill('6.5');
  await page.getByRole('button', { name: 'Save' }).click();
  await expect(adminDialog(page)).toBeVisible();
  await enterKey(page, ADMIN_KEY);
  await expect(page.getByText('Memory limits saved')).toBeVisible();
  await expect(page.getByText('lmforge service restart')).toBeVisible();
  expect(readFileSync(configFile('scoped'), 'utf8')).toContain('max_system_memory_gb = 6.5');
});

test('an engine without a key says how to set one', async ({ page }) => {
  await page.goto(`${keyless.url}/ui/observability`);
  await page.getByRole('button', { name: 'Enter key' }).click();
  await expect(dialog(page)).toContainText('has no API key');
  await expect(keyField(page)).toHaveCount(0);
});

test('nothing on the page needs the desktop app', async ({ page }) => {
  await page.goto(`${remote.url}/ui/settings`);
  await expect(page.getByLabel('Models directory')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Browse…' })).toHaveCount(0);
  await page.locator('.snav-item', { hasText: 'Daemon' }).click();
  await expect(page.getByText('can be restarted only there')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Restart daemon' })).toHaveCount(0);
  await page.locator('.snav-item', { hasText: 'About' }).click();
  await expect(page.getByRole('definition').filter({ hasText: new URL(remote.url).host })).toBeVisible();
});

test('the banner and the dialog are accessible', async ({ page }) => {
  await page.goto(`${locked.url}/ui/`);
  const serious = async (part: string) =>
    (await new AxeBuilder({ page }).include(part).analyze()).violations
      .filter((v) => v.impact === 'serious' || v.impact === 'critical')
      .map((v) => v.id);
  await expect(banner(page)).toBeVisible();
  expect(await serious('.key-banner')).toEqual([]);
  await page.getByRole('button', { name: 'Enter key' }).click();
  await enterKey(page, 'wrong');
  await expect(page.getByText('did not accept this key')).toBeVisible();
  expect(await serious('.key-dialog')).toEqual([]);
});
