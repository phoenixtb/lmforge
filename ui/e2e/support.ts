import type { Page } from '@playwright/test';

export const PAGES = [
  { path: '/ui', nav: 'Overview' },
  { path: '/ui/', nav: 'Overview' },
  { path: '/ui/models', nav: 'Library' },
  { path: '/ui/playground', nav: 'Playground' },
  { path: '/ui/observability', nav: 'Observability' },
  { path: '/ui/settings', nav: 'Open settings' },
];

/**
 * Collects everything that went wrong on the page, and keeps it off the public
 * network. Requests to another daemon than the one that served the page count
 * as wrong; Hugging Face gets an empty answer.
 */
export async function watch(page: Page, baseURL: string): Promise<string[]> {
  const problems: string[] = [];
  const { host } = new URL(baseURL);
  await page.route(
    (url) => url.host !== host,
    (route) => {
      const url = route.request().url();
      if (new URL(url).hostname !== 'huggingface.co') problems.push(`foreign request: ${url}`);
      return route.fulfill({ json: [] });
    },
  );
  page.on('pageerror', (error) => problems.push(`uncaught: ${error.message}`));
  page.on('console', (message) => {
    if (message.text().includes('Content Security Policy')) problems.push(message.text());
  });
  page.on('response', (response) => {
    if (response.status() >= 400) problems.push(`${response.status()} ${response.url()}`);
  });
  return problems;
}

export const navItem = (page: Page, name: string) =>
  page.getByRole('link', { name, exact: true }).or(page.getByRole('button', { name, exact: true }));
