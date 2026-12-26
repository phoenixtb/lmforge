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
