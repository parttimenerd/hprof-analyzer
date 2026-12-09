/**
 * Playwright test for the class-histogram "Group by" dropdown.
 *
 *   HPROF_HTML=/path/to/report.html npx playwright test histogram-grouping.spec.ts
 *
 * Checks that every grouping renders a grouped table, that instance totals are
 * exact (grouped sum == per-class sum over the same rows), that package depth
 * rolls nested packages up, and that "Class" restores the per-class table.
 */
import { test, expect, Page } from '@playwright/test';
import * as http from 'http';
import * as fs from 'fs';

const HTML_PATH = process.env.HPROF_HTML;
if (!HTML_PATH) throw new Error('Set HPROF_HTML env var to the path of the report HTML file');
const html = fs.readFileSync(HTML_PATH, 'utf8');

let server: http.Server;
let baseUrl: string;

test.beforeAll(async () => {
  server = http.createServer((_req, res) => {
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
    res.end(html);
  });
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  baseUrl = `http://127.0.0.1:${(server.address() as { port: number }).port}/`;
});
test.afterAll(() => new Promise<void>(resolve => server.close(() => resolve())));

async function open(page: Page) {
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  await page.goto(baseUrl);
  await page.waitForSelector('[data-testid="hist-group-by"]', { timeout: 30_000 });
  return errors;
}

/** Sum of the numbers in one column of the visible table body, parsed from
 *  the formatted cells ("1,234" / "1.2K" are not mixed: Instances uses fmtCount). */
async function columnTexts(page: Page, scope: string, colId: string): Promise<string[]> {
  return page.locator(`${scope} [data-column-id="${colId}"][role="cell"], ${scope} [data-column-id="${colId}"].rdt_TableCell`).allInnerTexts();
}

test('group-by dropdown offers all groupings and each renders a grouped table', async ({ page }) => {
  const errors = await open(page);
  const select = page.locator('[data-testid="hist-group-by"]').first();
  const options = await select.locator('option').allInnerTexts();
  expect(options).toEqual(['Class', 'Package', 'Superclass', 'Class loader', 'Category']);

  for (const value of ['package', 'superclass', 'loader', 'category']) {
    await select.selectOption(value);
    const grouped = page.locator('[data-testid="hist-grouped"]').first();
    await expect(grouped).toBeVisible();
    const keys = await columnTexts(page, '[data-testid="hist-grouped"]', 'key');
    expect(keys.length, `${value}: at least one group`).toBeGreaterThan(0);
    // No group key should be empty or a JS artefact.
    for (const k of keys) {
      expect(k.trim(), `${value}: group key`).not.toBe('');
      expect(k).not.toMatch(/undefined|NaN|\[object/);
    }
    await expect(grouped).toContainText('upper bound');
  }

  // Back to per-class view.
  await select.selectOption('class');
  await expect(page.locator('[data-testid="hist-grouped"]')).toHaveCount(0);
  expect(errors, 'no page errors').toEqual([]);
});

test('package depth rolls nested packages up', async ({ page }) => {
  await open(page);
  const select = page.locator('[data-testid="hist-group-by"]').first();
  await select.selectOption('package');
  const full = await columnTexts(page, '[data-testid="hist-grouped"]', 'key');
  await page.locator('[data-testid="hist-pkg-depth"]').first().selectOption('1');
  const depth1 = await columnTexts(page, '[data-testid="hist-grouped"]', 'key');
  expect(depth1.length).toBeLessThanOrEqual(full.length);
  for (const k of depth1) {
    if (!k.startsWith('(')) expect(k, 'depth-1 key has no dot').not.toContain('.');
  }
  expect(depth1).toContain('java');
});

test('grouped instance totals are exact', async ({ page }) => {
  await open(page);
  const parse = (t: string) => Number(t.replace(/[,\s]/g, ''));
  const select = page.locator('[data-testid="hist-group-by"]').first();
  // Per-class view with every row shown (the "< 0.1%" rows are hidden by default).
  const more = page.getByRole('button', { name: /Show [\d,]+ more rows/ }).first();
  if (await more.isVisible().catch(() => false)) await more.click();
  const perClass = (await columnTexts(page, '[data-testid="hist-classes"]', 'instances')).map(parse);
  expect(perClass.length).toBeGreaterThan(0);
  const perClassTotal = perClass.reduce((a, b) => a + b, 0);

  await select.selectOption('category');
  const grouped = (await columnTexts(page, '[data-testid="hist-grouped"]', 'instances')).map(parse);
  expect(grouped.reduce((a, b) => a + b, 0)).toBe(perClassTotal);
});
