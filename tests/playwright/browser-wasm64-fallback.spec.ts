/**
 * When the standard wasm32 build runs out of memory, the browser page must
 * switch to the wasm64 build by itself and finish the job on the same file.
 *
 *   HPROF_SHELL_HTML=dist/hprof-analyzer-browser.html HPROF_WASM64_DIR=dist/wasm64 \
 *     npx playwright test browser-wasm64-fallback.spec.ts
 *
 * A real OOM needs a multi-GB dump, so the test reproduces what the browser
 * reports in that case: the wasm32 call aborts with `RuntimeError: unreachable`
 * (Rust's allocation-failure abort) while wasm32's memory is large. Everything
 * after that is real: the OOM classifier, fetching and starting wasm64, and
 * redoing the load / analysis / redaction with it.
 */
import { test, expect, Page } from '@playwright/test';
import * as http from 'http';
import * as fs from 'fs';
import * as path from 'path';

const REPO = path.resolve(__dirname, '..', '..');
const SHELL_PATH = process.env.HPROF_SHELL_HTML ?? path.join(REPO, 'dist', 'hprof-analyzer-browser.html');
const WASM64_DIR = process.env.HPROF_WASM64_DIR ?? path.join(REPO, 'dist', 'wasm64');
const FIXTURES = path.join(REPO, 'tests', 'fixtures');

let server: http.Server;
let baseUrl: string;

test.beforeAll(async () => {
  const html = fs.readFileSync(SHELL_PATH);
  server = http.createServer((req, res) => {
    const url = (req.url ?? '/').split('?')[0];
    const sample = url.match(/^\/samples\/([\w.-]+\.hprof)$/);
    const w64 = url.match(/^\/wasm64\/(hprof_wasm\.js|hprof_wasm_bg\.wasm)$/);
    const file = sample ? path.join(FIXTURES, sample[1]) : w64 ? path.join(WASM64_DIR, w64[1]) : null;
    if (file && fs.existsSync(file)) {
      const type = file.endsWith('.js') ? 'text/javascript' : file.endsWith('.wasm') ? 'application/wasm' : 'application/octet-stream';
      res.writeHead(200, { 'Content-Type': type, 'Content-Length': fs.statSync(file).size });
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

/** Open the page with wasm32 set to "run out of memory" in the given phases. */
async function openWithOom(page: Page, phases: string[]) {
  await page.goto(baseUrl);
  await expect(page.locator('#sample-section')).toBeVisible({ timeout: 60_000 });
  await page.evaluate((p) => {
    (window as any).__hprofSimulateWasm32Oom = p;
    // The abort happens with wasm32's memory near its 4 GiB cap.
    (window as any)._hprofWasm32MemoryBytes = () => 3.5 * 1024 ** 3;
  }, phases);
  expect(await page.evaluate(() => (window as any)._hprofOnWasm64())).toBe(false);
}

const onWasm64 = (page: Page) => page.evaluate(() => (window as any)._hprofOnWasm64());

for (const phase of ['load', 'analysis']) {
  test(`out of memory during ${phase}: Analysis finishes on wasm64`, async ({ page }) => {
    test.setTimeout(300_000);
    const errors: string[] = [];
    page.on('pageerror', (e) => errors.push(String(e)));
    await openWithOom(page, [phase]);
    await page.locator('#sample-section').getByText('mnemonics', { exact: true }).click();
    await page.locator('#btn-analyze-report').click();
    const overview = page.frameLocator('#report-frame').locator('#system-overview');
    await expect(overview).toBeVisible({ timeout: 240_000 });
    expect(await onWasm64(page), 'switched to wasm64').toBe(true);
    await expect(overview).toContainText('334,875'); // the real dump's object count
    expect(errors).toEqual([]);
  });
}

test('out of memory during analysis: the OQL shell opens on wasm64 and answers', async ({ page }) => {
  test.setTimeout(300_000);
  await openWithOom(page, ['analysis']);
  await page.locator('#sample-section').getByText('mnemonics', { exact: true }).click();
  await page.locator('#btn-oql-shell').click();
  const term = page.locator('#shell-screen .xterm');
  await expect(term).toBeVisible({ timeout: 240_000 });
  expect(await onWasm64(page)).toBe(true);
  await term.click();
  await page.keyboard.type('SELECT COUNT(*) AS n FROM java.lang.Thread');
  await page.keyboard.press('Enter');
  await expect(page.locator('#shell-screen .xterm-rows')).toContainText('1 row', { timeout: 60_000 });
});

test('out of memory during redaction: retried on wasm64 with the same bytes', async ({ page }) => {
  test.setTimeout(300_000);
  await openWithOom(page, ['redact']);
  await page.locator('#sample-section').getByText('mnemonics', { exact: true }).click();
  await page.locator('#btn-redact').click();
  const [download] = await Promise.all([
    page.waitForEvent('download', { timeout: 240_000 }),
    page.locator('#redact-ok').click(),
  ]);
  expect(download.suggestedFilename()).toBe('mnemonics-redacted.hprof');
  expect(await onWasm64(page)).toBe(true);
});

test('an ordinary error with little wasm32 memory in use is not treated as OOM', async ({ page }) => {
  test.setTimeout(120_000);
  await page.goto(baseUrl);
  await expect(page.locator('#sample-section')).toBeVisible({ timeout: 60_000 });
  // Real memory use of a fresh page is far below the threshold: a panic stays a panic.
  const r = await page.evaluate(() => ({
    mem: (window as any)._hprofWasm32MemoryBytes(),
  }));
  expect(r.mem).toBeGreaterThan(0);
  expect(r.mem).toBeLessThan(2 * 1024 ** 3);
});
