/**
 * Browser-shell navigation: browser Back/Forward between the OQL shell and
 * the report, and "New file" keeping the loaded dump until another replaces it.
 *
 *   HPROF_SHELL_HTML=dist/hprof-analyzer-browser.html npx playwright test browser-navigation.spec.ts
 */
import { test, expect, Page } from '@playwright/test';
import * as http from 'http';
import * as fs from 'fs';
import * as path from 'path';

const REPO = path.resolve(__dirname, '..', '..');
const SHELL_PATH = process.env.HPROF_SHELL_HTML ?? path.join(REPO, 'dist', 'hprof-analyzer-browser.html');
const FIXTURES = path.join(REPO, 'tests', 'fixtures');

let server: http.Server;
let baseUrl: string;

test.beforeAll(async () => {
  const html = fs.readFileSync(SHELL_PATH);
  server = http.createServer((req, res) => {
    const url = (req.url ?? '/').split('?')[0];
    const m = url.match(/^\/samples\/([\w.-]+\.hprof)$/);
    if (m && fs.existsSync(path.join(FIXTURES, m[1]))) {
      const file = path.join(FIXTURES, m[1]);
      res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': fs.statSync(file).size });
      if (req.method === 'HEAD') return res.end();
      return fs.createReadStream(file).pipe(res);
    }
    if (url === '/' || url === '/index.html') {
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      return res.end(html);
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  baseUrl = `http://127.0.0.1:${(server.address() as { port: number }).port}/`;
});
test.afterAll(() => new Promise<void>((resolve) => server.close(() => resolve())));

const visible = (page: Page) =>
  page.evaluate(() =>
    ['upload-screen', 'report-screen', 'shell-screen'].find(
      (id) => {
        const el = document.getElementById(id);
        return !!el && getComputedStyle(el).display !== 'none';
      },
    ),
  );

async function openShell(page: Page, sample = 'mnemonics') {
  await page.goto(baseUrl);
  await expect(page.locator('#sample-section')).toBeVisible({ timeout: 60_000 });
  await page.locator('#sample-list').getByText(sample, { exact: true }).click();
  await expect(page.locator('#mode-buttons')).toBeVisible({ timeout: 60_000 });
  await page.locator('#btn-oql-shell').click();
  await expect(page.locator('#shell-screen')).toBeVisible({ timeout: 180_000 });
  await expect(page.locator('#shell-screen .xterm')).toBeVisible();
}

test('Show Report opens in-app; Back and Forward move between shell and report', async ({ page }) => {
  test.setTimeout(240_000);
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  let popups = 0;
  page.context().on('page', () => popups++);

  await openShell(page);
  // Leave a marker in the terminal so we can tell it was kept.
  await page.locator('#shell-screen .xterm').click();
  await page.keyboard.type('/help');
  await page.keyboard.press('Enter');
  await expect(page.locator('#shell-screen .xterm-rows')).toContainText('/help', { timeout: 10_000 });

  await page.locator('#btn-show-report').click();
  await expect(page.frameLocator('#report-frame').locator('#system-overview')).toBeVisible({ timeout: 60_000 });
  expect(await visible(page)).toBe('report-screen');
  expect(popups, 'no new tab').toBe(0);

  await page.goBack();
  expect(await visible(page)).toBe('shell-screen');
  // Same terminal, scrollback intact.
  await expect(page.locator('#shell-screen .xterm-rows')).toContainText('/help');

  await page.goForward();
  expect(await visible(page)).toBe('report-screen');
  await expect(page.frameLocator('#report-frame').locator('#system-overview')).toBeVisible();

  // The report's own "OQL Shell" button goes back to the same terminal too.
  await page.frameLocator('#report-frame').locator('.wasm-nav-btn', { hasText: 'OQL Shell' }).click();
  expect(await visible(page)).toBe('shell-screen');
  await expect(page.locator('#shell-screen .xterm-rows')).toContainText('/help');
  expect(errors).toEqual([]);
});

test('New file keeps the dump: Back and the "Back to" link return to it', async ({ page }) => {
  test.setTimeout(240_000);
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(String(e)));

  await openShell(page);
  await page.locator('#btn-disconnect').click(); // labelled "↩ New file" in WASM mode
  expect(await visible(page)).toBe('upload-screen');
  // Clean upload screen: no stale "choose a mode" state from the last file.
  await expect(page.locator('#mode-buttons')).toBeHidden();
  const resume = page.locator('#resume-session');
  await expect(resume).toBeVisible();
  await expect(resume).toContainText('mnemonics');

  await page.goBack();
  expect(await visible(page)).toBe('shell-screen');
  // The dump is still loaded: a query still answers.
  await page.locator('#shell-screen .xterm').click();
  await page.keyboard.type('SELECT COUNT(*) AS n FROM java.lang.Thread');
  await page.keyboard.press('Enter');
  await expect(page.locator('#shell-screen .xterm-rows')).toContainText('1 row', { timeout: 30_000 });

  await page.locator('#btn-disconnect').click();
  await resume.click();
  expect(await visible(page)).toBe('shell-screen');

  // Loading another dump replaces the first: the link then names the new one.
  await page.locator('#btn-disconnect').click();
  await page.locator('#sample-list').getByText('philosophers', { exact: true }).click();
  await page.locator('#btn-oql-shell').click();
  await expect(page.locator('#server-url-display')).toContainText('philosophers', { timeout: 180_000 });
  await page.locator('#btn-disconnect').click();
  await expect(resume).toContainText('philosophers');
  expect(errors).toEqual([]);
});

test('a stale #report-screen URL without a loaded dump shows the upload screen', async ({ page }) => {
  await page.goto(baseUrl + '#report-screen');
  await expect(page.locator('#sample-section')).toBeVisible({ timeout: 60_000 });
  expect(await visible(page)).toBe('upload-screen');
});
