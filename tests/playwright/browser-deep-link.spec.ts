/**
 * Deep link into the browser shell (WASM build): `index.html?dump=<url>` fetches
 * the dump and starts a mode without any clicks; the default mode `full` runs
 * Full Analysis and ends on the full interactive report. The talk slides open
 * every demo's dump this way.
 *
 *   HPROF_SHELL_HTML=dist/hprof-analyzer-browser.html npx playwright test browser-deep-link.spec.ts
 *
 * The page is served with tests/fixtures/ as its samples/ directory, like
 * browser-sample-analysis.spec.ts.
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

test('?dump=<url> loads the dump and opens the full report without a click', async ({ page }) => {
  test.setTimeout(240_000);
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(String(e)));

  await page.goto(`${baseUrl}index.html?dump=samples/dump_4_philosophers.hprof`);

  const frame = page.frameLocator('#report-frame');
  const overview = frame.locator('#system-overview');
  await expect(overview).toBeVisible({ timeout: 200_000 });
  const dd = overview.locator('dl.summary-grid dt', { hasText: /^Total Objects$/ }).locator('xpath=following-sibling::dd[1]');
  expect(Number((await dd.innerText()).replace(/[^0-9]/g, '')), 'Total Objects').toBeGreaterThan(1000);
  expect(errors, 'page errors').toEqual([]);
});

test('?dump= with a missing file says so on the upload screen', async ({ page }) => {
  test.setTimeout(120_000);
  await page.goto(`${baseUrl}index.html?dump=samples/no-such-dump.hprof`);
  await expect(page.locator('#wasm-load-status')).toContainText('Failed to fetch no-such-dump', { timeout: 60_000 });
  await expect(page.locator('#report-screen')).toBeHidden();
});

test('?dump= with an unknown mode names the valid modes', async ({ page }) => {
  test.setTimeout(120_000);
  await page.goto(`${baseUrl}index.html?dump=samples/dump_4_philosophers.hprof&mode=bogus`);
  await expect(page.locator('#wasm-load-status')).toContainText('Unknown mode "bogus"', { timeout: 60_000 });
  await expect(page.locator('#wasm-load-status')).toContainText('full, analysis, shell');
});
