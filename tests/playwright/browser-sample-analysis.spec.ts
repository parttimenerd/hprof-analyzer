/**
 * The browser shell (WASM build) analyses a sample dump end to end: click a
 * sample card, choose "Analysis", and the inline report must show the dump's
 * real numbers.
 *
 *   HPROF_SHELL_HTML=dist/hprof-analyzer-browser.html npx playwright test browser-sample-analysis.spec.ts
 *
 * Regressions: the inline report was handed the HTML report string instead of
 * the JSON report object, so every value rendered as 0 (c2c9aa93); and it was
 * a separate, simpler renderer that looked different from "Full Report".
 *
 * The page is served with tests/fixtures/ as its samples/ directory, exactly
 * how GitHub Pages serves docs/samples/.
 */
import { test, expect } from '@playwright/test';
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

/** "Total Objects" from a report's System Overview summary grid. */
async function totalObjects(root: import('@playwright/test').Locator): Promise<number> {
  const dd = root.locator('dl.summary-grid dt', { hasText: /^Total Objects$/ }).locator('xpath=following-sibling::dd[1]');
  return Number((await dd.innerText()).replace(/[^0-9]/g, ''));
}

test('sample dump → Analysis shows the full report inline, with one toolbar', async ({ page }) => {
  test.setTimeout(240_000);
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(String(e)));

  await page.goto(baseUrl);
  await expect(page.locator('#sample-section')).toBeVisible({ timeout: 60_000 });
  await page.locator('#sample-section').getByText('philosophers', { exact: true }).click();
  await expect(page.locator('#mode-buttons')).toBeVisible({ timeout: 60_000 });
  await page.locator('#btn-analyze-report').click();

  // The inline report is the same HTML document "Full Report" opens, in a frame.
  const frame = page.frameLocator('#report-frame');
  const overview = frame.locator('#system-overview');
  await expect(overview).toBeVisible({ timeout: 200_000 });

  // The real dump has thousands of objects; 0 means the viewer got no data.
  const objects = await totalObjects(overview);
  expect(objects, 'Total Objects').toBeGreaterThan(1000);
  await expect(frame.locator('[data-testid="hist-classes"]').first()).toContainText('java.lang.String');

  // One toolbar: the shell's bar is hidden, the report's embedded bar
  // carries the shell navigation.
  await expect(page.locator('#report-screen #report-topbar')).toBeHidden();
  const nav = frame.locator('.wasm-nav-bar');
  await expect(nav).toBeVisible();

  // "New tab" opens the same report.
  const [tab] = await Promise.all([
    page.context().waitForEvent('page'),
    nav.getByRole('button', { name: /New tab/ }).click(),
  ]);
  await tab.waitForSelector('#system-overview', { timeout: 60_000 });
  expect(await totalObjects(tab.locator('#system-overview'))).toBe(objects);
  // Opened on its own (not in a frame), the report has no embedded bar or footer.
  await expect(tab.locator('.wasm-nav-bar')).toHaveCount(0);
  await expect(tab.locator('[data-testid="embed-footer"]')).toHaveCount(0);
  await tab.close();

  // The report ends with the shell's footer; its install button opens the
  // shell's Setup & Usage dialog over the report.
  const footer = frame.locator('[data-testid="embed-footer"]');
  await expect(footer).toContainText('or install it locally');
  for (const t of ['GitHub', 'MIT License', 'Setup & Usage', 'Theme']) await expect(footer).toContainText(t);
  await footer.getByRole('button', { name: /install it locally/ }).click();
  await expect(page.locator('#setup-modal')).toBeVisible();
  await page.locator('#btn-close-setup').click();
  await expect(page.locator('#setup-modal')).toBeHidden();

  // "OQL Shell" switches the shell to its query screen.
  await nav.getByRole('button', { name: /OQL Shell/ }).click();
  await expect(page.locator('#shell-screen')).toBeVisible();

  expect(errors).toEqual([]);
});

test('OQL shell: an empty INSTANCEOF <interface> result explains itself', async ({ page }) => {
  test.setTimeout(240_000);
  await page.goto(baseUrl);
  await expect(page.locator('#sample-section')).toBeVisible({ timeout: 60_000 });
  await page.locator('#sample-section').getByText('philosophers', { exact: true }).click();
  await page.locator('#btn-oql-shell').click();
  const term = page.locator('#shell-screen .xterm');
  await expect(term).toBeVisible({ timeout: 180_000 });
  await term.click();
  await page.keyboard.type('SELECT * FROM INSTANCEOF java.io.Closeable');
  await page.keyboard.press('Enter');
  await expect(page.locator('#shell-screen .xterm-rows')).toContainText('no subclasses', { timeout: 30_000 });
  // And reference paths answer in the browser (they used to error).
  await page.keyboard.type('SELECT @name AS name FROM java.lang.Thread');
  await page.keyboard.press('Enter');
  await expect(page.locator('#shell-screen .xterm-rows')).toContainText('main', { timeout: 30_000 });
});
