/**
 * The browser shell (WASM build) analyses a sample dump end to end: click a
 * sample card, choose "Analysis", and the inline report must show the dump's
 * real numbers.
 *
 *   HPROF_SHELL_HTML=dist/hprof-analyzer-browser.html npx playwright test browser-sample-analysis.spec.ts
 *
 * Regression: the inline report was handed the HTML report string instead of
 * the JSON report object, so every value rendered as 0 (c2c9aa93).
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

/** KPI tile value by its label ("Objects", "GC roots", ...). */
async function kpi(page: import('@playwright/test').Page, label: string): Promise<string> {
  const tile = page.locator('#report-container .rpt-kpi').filter({
    has: page.locator('.rpt-kpi-label', { hasText: new RegExp(`^${label}$`) }),
  });
  return (await tile.locator('.rpt-kpi-value').innerText()).trim();
}

test('sample dump → Analysis shows a populated report', async ({ page }) => {
  test.setTimeout(240_000);
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(String(e)));

  await page.goto(baseUrl);
  await expect(page.locator('#sample-section')).toBeVisible({ timeout: 60_000 });
  await page.locator('#sample-section').getByText('philosophers', { exact: true }).click();
  await expect(page.locator('#mode-buttons')).toBeVisible({ timeout: 60_000 });
  await page.locator('#btn-analyze-report').click();

  await expect(page.locator('#report-screen')).toBeVisible({ timeout: 200_000 });
  await expect(page.locator('#report-container .rpt-kpi').first()).toBeVisible();

  // The real dump has thousands of objects and GC roots; 0 means the viewer
  // got no report data.
  const objects = Number((await kpi(page, 'Objects')).replace(/,/g, ''));
  const roots = Number((await kpi(page, 'GC roots')).replace(/,/g, ''));
  expect(objects, 'Objects tile').toBeGreaterThan(1000);
  expect(roots, 'GC roots tile').toBeGreaterThan(0);
  expect(await kpi(page, 'Total reachable heap')).not.toMatch(/^0(\.0)?\s*B$/);
  await expect(page.locator('#report-container')).toContainText('java.lang.String');
  expect(errors).toEqual([]);
});
