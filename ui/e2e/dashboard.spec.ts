import AxeBuilder from '@axe-core/playwright';
import { expect, test } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { configFile, DAEMONS } from './daemons';
import { navItem, PAGES, watch } from './support';

/** Accessibility rules the dashboard broke before this test existed. Only remove entries. */
const KNOWN_VIOLATIONS = [
  '/ui/ color-contrast',
  '/ui/models color-contrast',
  '/ui/playground color-contrast',
  '/ui/observability color-contrast',
  '/ui/observability scrollable-region-focusable',
  '/ui/observability select-name',
  '/ui/settings color-contrast',
];

test.describe('every page opens from its own URL', () => {
  for (const { path, nav } of PAGES) {
    test(path, async ({ page }) => {
      const problems = await watch(page, DAEMONS.local.url);
      await page.goto(path);
      await expect(navItem(page, nav)).toHaveClass(/active/);
      await expect(page.locator('.footer-status')).toHaveText('Ready');
      await expect
        .poll(() => page.evaluate(() => [...document.images].every((i) => i.naturalWidth > 0)))
        .toBe(true);
      expect(problems).toEqual([]);
    });
  }
});

test('navigation stays under /ui and marks the current page', async ({ page }) => {
  const problems = await watch(page, DAEMONS.local.url);
  await page.goto('/ui/');
  for (const { path, nav } of PAGES.slice(1).reverse()) {
    await navItem(page, nav).click();
    await expect(page).toHaveURL(new RegExp(`${path.replace(/\/$/, '')}/?$`));
    await expect(navItem(page, nav)).toHaveClass(/active/);
    await expect(page.locator('.nav-item.active, .settings-btn.active')).toHaveCount(1);
  }
  expect(problems).toEqual([]);
});

test('saving a setting writes it to the config file', async ({ page }) => {
  const problems = await watch(page, DAEMONS.local.url);
  await page.goto('/ui/settings');
  await page.locator('.snav-item', { hasText: 'Catalog' }).click();
  await page.getByLabel('Catalog directory').fill('/tmp/e2e-catalogs');
  await page.locator('.setting-actions .btn--primary').click();
  await expect(page.getByText('Catalog directory updated')).toBeVisible();
  const config = readFileSync(configFile('local'), 'utf8');
  expect(config).toContain('catalogs_dir = "/tmp/e2e-catalogs"');
  expect(problems).toEqual([]);
});

test('a memory limit is saved, waits for a restart, and can be removed', async ({ page }) => {
  test.skip(process.platform === 'darwin', 'oMLX manages its memory itself');
  const problems = await watch(page, DAEMONS.local.url);
  await page.goto('/ui/settings');
  await page.locator('.snav-item', { hasText: 'Memory' }).click();
  const field = page.getByLabel('System memory limit');
  const save = page.getByRole('button', { name: 'Save' });
  const waits = page.getByText('starts to work after a restart');
  await expect(page.getByText(/GB installed, .* GB free now/).last()).toBeVisible();

  await field.fill('0');
  await expect(save).toBeDisabled();
  await field.fill('6.5');
  await save.click();
  await expect(waits).toBeVisible();
  expect(readFileSync(configFile('local'), 'utf8')).toContain('max_system_memory_gb = 6.5');

  await page.reload();
  await page.locator('.snav-item', { hasText: 'Memory' }).click();
  await expect(field).toHaveValue('6.5');
  await expect(waits).toBeVisible();
  const { violations } = await new AxeBuilder({ page }).include('.settings-content').analyze();
  expect(violations.filter((v) => v.impact === 'serious' || v.impact === 'critical')).toEqual([]);

  await field.fill('');
  await save.click();
  await expect(waits).toBeHidden();
  expect(readFileSync(configFile('local'), 'utf8')).not.toContain('max_system_memory_gb');
  expect(problems).toEqual([]);
});

test('the overview tells what models and other programs take of the GPU memory', async ({ page }) => {
  const problems = await watch(page, DAEMONS.local.url);
  const change = (path: string, change: (answer: any) => void) =>
    page.route(`**${path}`, async (route) => {
      const response = await route.fetch();
      const json = await response.json();
      change(json);
      await route.fulfill({ response, json });
    });
  const slot = { model_id: 'qwen3:4b:4bit', port: 11431, status: 'ready', idle_secs: 0, vram_est_gb: 8.4, ngl: 99 };
  await page.route('**/lf/status/stream', async (route) => {
    const status = await (await page.request.get(`${DAEMONS.local.url}/lf/status`)).json();
    status.running_models = [slot];
    await route.fulfill({ contentType: 'text/event-stream', body: `data: ${JSON.stringify(status)}\n\n` });
  });
  await change('/lf/hardware', (h) => Object.assign(h, { gpu_vendor: 'nvidia', vram_gb: 15.5, unified_mem: false }));
  await change('/lf/sysinfo', (s) => Object.assign(s.gpu, { mem_total_mb: 16384, mem_used_mb: 10752 }));

  await page.goto('/ui/');
  await expect(page.locator('.cap-nums')).toHaveText('models 8.4 · other programs 2.1 · 5.5 of 16.0 GB free');
  expect(problems).toEqual([]);
});

test('no page adds a serious accessibility violation', async ({ page }) => {
  await watch(page, DAEMONS.local.url);
  const found = new Set<string>();
  for (const { path, nav } of PAGES.slice(1)) {
    await page.goto(path);
    await expect(navItem(page, nav)).toHaveClass(/active/);
    const { violations } = await new AxeBuilder({ page }).analyze();
    for (const v of violations) {
      if (v.impact === 'serious' || v.impact === 'critical') found.add(`${path} ${v.id}`);
    }
  }
  expect([...found].filter((v) => !KNOWN_VIOLATIONS.includes(v))).toEqual([]);
});
