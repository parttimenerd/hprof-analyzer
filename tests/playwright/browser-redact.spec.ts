/**
 * The browser shell's "Redact" card: pick a sample dump, choose a mode, and
 * the downloaded file must be exactly what the CLI produces.
 *
 *   HPROF_SHELL_HTML=dist/hprof-analyzer-browser.html HPROF_BIN=target/ci/hprof-analyzer \
 *     npx playwright test browser-redact.spec.ts
 *
 * HPROF_BIN (the CLI) enables the byte-for-byte comparison with
 * `hprof-analyzer redact`; without it the test still checks the file is a
 * valid, changed HPROF dump.
 */
import { test, expect, Page } from '@playwright/test';
import * as http from 'http';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { execFileSync } from 'child_process';

const REPO = path.resolve(__dirname, '..', '..');
const SHELL_PATH = process.env.HPROF_SHELL_HTML ?? path.join(REPO, 'dist', 'hprof-analyzer-browser.html');
const FIXTURES = path.join(REPO, 'tests', 'fixtures');
const SAMPLE = 'philosophers';
const SAMPLE_FILE = path.join(FIXTURES, 'dump_4_philosophers.hprof');
const BIN = process.env.HPROF_BIN;

let server: http.Server;
let baseUrl: string;
let tmp: string;

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'hprof-redact-'));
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
test.afterAll(async () => {
  await new Promise<void>((resolve) => server.close(() => resolve()));
  fs.rmSync(tmp, { recursive: true, force: true });
});

async function openRedactDialog(page: Page) {
  await page.goto(baseUrl);
  await expect(page.locator('#sample-section')).toBeVisible({ timeout: 60_000 });
  await page.locator('#sample-list').getByText(SAMPLE, { exact: true }).click();
  await expect(page.locator('#mode-buttons')).toBeVisible({ timeout: 60_000 });
  await page.locator('#btn-redact').click();
  const dialog = page.locator('#redact-dialog');
  await expect(dialog).toBeVisible();
  return dialog;
}

for (const mode of ['lean', 'complete'] as const) {
  test(`redact card (${mode}) downloads the same file the CLI writes`, async ({ page }) => {
    test.setTimeout(180_000);
    const errors: string[] = [];
    page.on('pageerror', (e) => errors.push(String(e)));

    const dialog = await openRedactDialog(page);
    // The dialog says what redaction keeps, so nobody mistakes it for anonymisation.
    await expect(dialog).toContainText('Always kept');
    await dialog.locator(`input[value="${mode}"]`).check();
    const [download] = await Promise.all([
      page.waitForEvent('download', { timeout: 120_000 }),
      dialog.locator('#redact-ok').click(),
    ]);
    expect(download.suggestedFilename()).toBe('philosophers-redacted.hprof');
    const out = path.join(tmp, `web-${mode}.hprof`);
    await download.saveAs(out);
    await expect(page.locator('#redact-dialog')).toHaveCount(0);
    await expect(page.locator('#wasm-load-status')).toContainText(`Redacted (${mode})`);

    const web = fs.readFileSync(out);
    const orig = fs.readFileSync(SAMPLE_FILE);
    expect(web.subarray(0, 18).toString('latin1')).toBe('JAVA PROFILE 1.0.2');
    expect(web.equals(orig), 'redacted output differs from the original').toBe(false);

    if (BIN) {
      const cli = path.join(tmp, `cli-${mode}.hprof`);
      const args = ['redact', SAMPLE_FILE, cli];
      if (mode === 'complete') args.splice(1, 0, '--complete');
      execFileSync(BIN, args, { stdio: 'ignore' });
      expect(web.equals(fs.readFileSync(cli)), 'browser output == `hprof-analyzer redact` output').toBe(true);
    }
    expect(errors).toEqual([]);
  });
}

test('cancel and Escape close the redact dialog without downloading', async ({ page }) => {
  test.setTimeout(120_000);
  let downloads = 0;
  page.on('download', () => downloads++);
  let dialog = await openRedactDialog(page);
  await dialog.locator('#redact-cancel').click();
  await expect(page.locator('#redact-dialog')).toHaveCount(0);

  await page.locator('#btn-redact').click();
  dialog = page.locator('#redact-dialog');
  await expect(dialog).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(page.locator('#redact-dialog')).toHaveCount(0);
  await page.waitForTimeout(500);
  expect(downloads).toBe(0);
});

test('redact dialog follows the light and dark theme', async ({ page }) => {
  test.setTimeout(120_000);
  const luminance = async () => page.locator('#redact-dialog .redact-dialog-inner').evaluate((el) => {
    const [r, g, b] = getComputedStyle(el).backgroundColor.match(/\d+/g)!.map(Number);
    return (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255;
  });
  await page.addInitScript(() => localStorage.setItem('hprof-theme', 'light'));
  await openRedactDialog(page);
  expect(await luminance(), 'light theme → light dialog').toBeGreaterThan(0.8);

  await page.addInitScript(() => localStorage.setItem('hprof-theme', 'dark'));
  await openRedactDialog(page);
  expect(await luminance(), 'dark theme → dark dialog').toBeLessThan(0.2);
});
