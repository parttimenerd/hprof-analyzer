/**
 * Checks that report sections render the data the report actually contains.
 *
 *   HPROF_HTML=report.html HPROF_JSON=report.json npx playwright test report-sections.spec.ts
 *
 * HPROF_JSON is the same analysis rendered as JSON, so every assertion is
 * "the page shows what the model says", independent of the fixture's values.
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

let server: http.Server;
let baseUrl: string;
test.beforeAll(async () => {
  server = http.createServer((_q, r) => { r.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }); r.end(html); });
  await new Promise<void>((res) => server.listen(0, '127.0.0.1', res));
  baseUrl = `http://127.0.0.1:${(server.address() as { port: number }).port}/`;
});
test.afterAll(() => new Promise<void>((res) => server.close(() => res())));

async function open(page: Page) {
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  await page.goto(baseUrl);
  await page.waitForSelector('#system-overview', { timeout: 30_000 });
  return errors;
}

test('waste breakdown lists every quantified signal with working links', async ({ page }) => {
  const errors = await open(page);
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const rows = (report.waste_breakdown ?? []).filter((w: any) => w.bytes > 0);
  const section = page.locator('[data-testid="waste-breakdown"]');
  if (rows.length === 0) {
    await expect(section).toHaveCount(0);
    return;
  }
  await expect(section).toBeVisible();
  for (const r of rows) await expect(section).toContainText(r.title);
  // Every anchor link must resolve to an element on the page.
  const hrefs = await section.locator('a[href^="#"]').evaluateAll((as) => as.map((a) => a.getAttribute('href')));
  for (const h of hrefs) {
    expect(await page.locator(`[id="${h!.slice(1)}"]`).count(), `anchor ${h} exists`).toBeGreaterThan(0);
  }
  expect(errors).toEqual([]);
});

test('biggest objects show the dominator chain when the report has one', async ({ page }) => {
  await open(page);
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const objs: any[] = report.top.biggest_objects ?? [];
  const withChain = objs.filter((o) => (o.holder_chain?.length ?? 0) > 0);
  const header = page.getByRole('columnheader', { name: 'Dominated by' });
  if (withChain.length === 0) {
    await expect(header).toHaveCount(0);
    return;
  }
  await expect(header.first()).toBeVisible();
  const chains = await page.locator('[data-testid="holder-chain"]').allInnerTexts();
  expect(chains.length).toBeGreaterThan(0);
  // The first object's immediate dominator class must appear in some breadcrumb.
  expect(chains.join('\n')).toContain(withChain[0].holder_chain[0]);
});

test('retention concentration shows exact retained bytes, not 0', async ({ page }) => {
  await open(page);
  const rc = report.overview.retention_concentration;
  test.skip(!rc || !(rc.top1_retained > 0), 'no exact retention bytes in this report');
  const section = page.locator('#retention-concentration');
  await expect(section).toBeVisible();
  const cells = await section.locator('[data-column-id="retained"][role="cell"]').allInnerTexts();
  expect(cells.length).toBe(3);
  for (const c of cells) {
    expect(c.trim(), 'retained cell').not.toBe('—');
    expect(c.trim(), 'retained cell').not.toMatch(/^0(\.0+)?\s*(B|KB)?$/);
  }
});

test('field stats section appears exactly when the report has field stats', async ({ page }) => {
  await open(page);
  const classes = report.field_stats?.classes ?? [];
  const section = page.locator('[data-testid="field-stats"]');
  if (classes.length === 0) {
    await expect(section).toHaveCount(0);
    return;
  }
  await expect(section).toBeVisible();
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const firstWithField = classes.find((c: any) => c.ref_fields.length > 0);
  if (firstWithField) {
    await expect(section).toContainText(firstWithField.ref_fields[0].field_name);
  }
});

test('reference chains show every cluster of the report', async ({ page }) => {
  await open(page);
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const classes: any[] = report.reference_chains ?? [];
  const section = page.locator('[data-testid="reference-chains"]');
  if (classes.length === 0) {
    await expect(section).toHaveCount(0);
    return;
  }
  await expect(section).toBeVisible();
  const total = classes.reduce((n, c) => n + c.clusters.length, 0);
  await expect(section.locator('[data-testid="refchain-row"]')).toHaveCount(total);
  // The first class's top chain appears step by step.
  for (const step of classes[0].clusters[0].chain) await expect(section).toContainText(step);
});

/** Left edges of the header cells and of the first body row's cells. */
async function columnEdges(table: import('@playwright/test').Locator) {
  return table.evaluate((tb) => ({
    th: [...tb.querySelectorAll(':scope > thead th')].map((e) => Math.round(e.getBoundingClientRect().left)),
    td: [...tb.querySelectorAll(':scope > tbody > tr:first-child > td')].map((e) => Math.round(e.getBoundingClientRect().left)),
  }));
}

test('inner tables keep header and body columns aligned', async ({ page }) => {
  await open(page);
  // Reference chains: one table per class.
  const rc = page.locator('[data-testid="reference-chains"] table.std');
  if ((report.reference_chains ?? []).length > 0) {
    const { th, td } = await columnEdges(rc.first());
    expect(th.length).toBe(4);
    expect(td, 'reference-chain columns aligned').toEqual(th);
  }
  // Grouped histogram: expand the first group's member table.
  const select = page.locator('[data-testid="hist-group-by"]').first();
  await select.selectOption('package');
  const grouped = page.locator('[data-testid="hist-grouped"]').first();
  await grouped.locator('[role="row"] button').first().click();
  const members = grouped.locator('table.std').first();
  await expect(members).toBeVisible();
  const { th, td } = await columnEdges(members);
  expect(th.length).toBe(4);
  expect(td, 'group member columns aligned').toEqual(th);
});
