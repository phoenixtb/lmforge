import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const PAGES = [
  { path: '/ui', nav: 'Overview' },
  { path: '/ui/', nav: 'Overview' },
  { path: '/ui/models', nav: 'Library' },
  { path: '/ui/playground', nav: 'Playground' },
  { path: '/ui/observability', nav: 'Observability' },
  { path: '/ui/settings', nav: 'Open settings' },
];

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

/** Collects everything that went wrong on the page, and keeps it off the public network. */
async function watch(page: Page): Promise<string[]> {
  const problems: string[] = [];
  await page.route(
    (url) => url.hostname !== 'localhost',
    (route) => route.fulfill({ json: [] }),
  );
  page.on('pageerror', (error) => problems.push(`uncaught: ${error.message}`));
  page.on('response', (response) => {
    if (response.status() >= 400) problems.push(`${response.status()} ${response.url()}`);
  });
  return problems;
}

const navItem = (page: Page, name: string) =>
  page.getByRole('link', { name, exact: true }).or(page.getByRole('button', { name, exact: true }));

test.describe('every page opens from its own URL', () => {
  for (const { path, nav } of PAGES) {
    test(path, async ({ page }) => {
      const problems = await watch(page);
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
  const problems = await watch(page);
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
  const problems = await watch(page);
  await page.goto('/ui/settings');
  await page.locator('.snav-item', { hasText: 'Catalog' }).click();
  await page.getByLabel('Catalog directory').fill('/tmp/e2e-catalogs');
  await page.locator('.setting-actions .btn--primary').click();
  await expect(page.getByText('Catalog directory updated')).toBeVisible();
  const config = readFileSync(join(process.env.LMFORGE_E2E_HOME!, '.lmforge/config.toml'), 'utf8');
  expect(config).toContain('catalogs_dir = "/tmp/e2e-catalogs"');
  expect(problems).toEqual([]);
});

test('no page adds a serious accessibility violation', async ({ page }) => {
  await watch(page);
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
