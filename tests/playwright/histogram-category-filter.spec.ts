/**
 * Playwright test: class histogram category buttons re-run the class filter.
 *
 * Regression for CHANGELOG "HTML report: histogram category buttons could show
 * stale rows" — after typing a class filter and switching category, the table
 * kept the rows of the previous category.
 *
 *   HPROF_HTML=report.html HPROF_JSON=report.json \
 *     npx playwright test histogram-category-filter.spec.ts
 *
 * Needs a report with at least two categories in the histogram (jdk + other is
 * the case for every JVM dump, e.g. tests/fixtures/dump_4_philosophers.hprof).
 */
import { test, expect, Page } from '@playwright/test';
import * as http from 'http';
import * as fs from 'fs';

const HTML_PATH = process.env.HPROF_HTML;
const JSON_PATH = process.env.HPROF_JSON;
if (!HTML_PATH || !JSON_PATH) throw new Error('Set HPROF_HTML and HPROF_JSON');
const html = fs.readFileSync(HTML_PATH, 'utf8');
// eslint-disable-next-line @typescript-eslint/no-explicit-any
const report: any = JSON.parse(fs.readFileSync(JSON_PATH, 'utf8'));
const JDK_PREFIX = /^(java|javax|jdk|sun|com\.sun)\./;
const categoryOf = new Map<string, string>(
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  report.overview.histogram.map((r: any) => [r.pretty_class, r.category || (JDK_PREFIX.test(r.pretty_class) ? 'jdk' : 'other')]),
);

let server: http.Server;
let baseUrl: string;
test.beforeAll(async () => {
  server = http.createServer((_q, r) => { r.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }); r.end(html); });
  await new Promise<void>((res) => server.listen(0, '127.0.0.1', res));
  baseUrl = `http://127.0.0.1:${(server.address() as { port: number }).port}/`;
});
test.afterAll(() => new Promise<void>((res) => server.close(() => res())));

/** The histogram widget root: the nearest ancestor of the class table that also holds the filter box. */
function histogram(page: Page) {
  return page
    .getByLabel('Filter histogram by class name or regex')
    .first()
    .locator('xpath=ancestor::div[.//*[@data-testid="hist-classes"]][1]');
}

/** Class names currently shown (longest known class contained in each row's class cell). */
async function shownClasses(page: Page): Promise<string[]> {
  const cells = await histogram(page).locator('[data-testid="hist-classes"] [data-column-id="pretty_class"]').allInnerTexts();
  const names = [...categoryOf.keys()];
  const out: string[] = [];
  for (const cell of cells) {
    const hit = names.filter((n) => cell.includes(n)).sort((a, b) => b.length - a.length)[0];
    if (hit) out.push(hit);
  }
  return out;
}

test('switching category re-applies the class filter (no stale rows)', async ({ page }) => {
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  await page.goto(baseUrl);
  const hist = histogram(page);
  await hist.waitFor({ timeout: 30_000 });

  // Show every row so small classes are not hidden by the 0.1% cut-off.
  const more = hist.getByRole('button', { name: /more rows/ });
  if (await more.count()) await more.first().click();

  const filter = page.getByLabel('Filter histogram by class name or regex').first();
  await filter.fill('a'); // matches most class names, in both categories
  const all = await shownClasses(page);
  expect(all.length, 'filter "a" leaves rows').toBeGreaterThan(0);
  expect(new Set(all.map((c) => categoryOf.get(c))).size, 'rows from at least two categories').toBeGreaterThan(1);

  const labels = await hist.getByRole('button').filter({ hasText: /^(JDK|Framework|Other)$/ }).allInnerTexts();
  expect(labels.length, 'category buttons shown').toBeGreaterThanOrEqual(2);

  let previous: string[] = all;
  for (const label of labels) {
    await hist.getByRole('button', { name: label, exact: true }).click();
    const rows = await shownClasses(page);
    expect(rows.length, `${label}: rows`).toBeGreaterThan(0);
    for (const c of rows) {
      expect(categoryOf.get(c), `${label}: "${c}" is in the wrong category`).toBe(label.toLowerCase());
      expect(c.toLowerCase(), `${label}: "${c}" does not match the filter`).toContain('a');
    }
    // The stale-rows bug showed the previous category's rows again.
    if (previous !== all) expect(rows.some((c) => previous.includes(c)), `${label}: still shows previous category rows`).toBe(false);
    previous = rows;
  }
  // Back to All: rows from both categories again.
  await hist.getByRole('button', { name: 'All', exact: true }).click();
  const back = await shownClasses(page);
  expect(new Set(back.map((c) => categoryOf.get(c))).size).toBeGreaterThan(1);
  expect(errors, 'no page errors').toEqual([]);
});
