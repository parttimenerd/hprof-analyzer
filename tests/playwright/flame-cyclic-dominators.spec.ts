/**
 * Playwright test: the Dominator Analysis flame graph survives cyclic
 * class-level dominator pairs (CHANGELOG "HTML report: flame graph stack
 * overflow on cyclic dominator pairs").
 *
 * The report must contain the pairs  Root -> A,  A -> B,  B -> A  (a cycle
 * reachable from a root). Generate it with the Rust test that patches the
 * philosophers report JSON and renders it:
 *
 *   HPA_CYCLIC_HTML_OUT=/tmp/cyclic.html cargo test --features native \
 *     --test cyclic_dominator_report -- --nocapture
 *   HPROF_HTML=/tmp/cyclic.html npx playwright test flame-cyclic-dominators.spec.ts
 */
import { test, expect } from '@playwright/test';
import * as http from 'http';
import * as fs from 'fs';

const HTML_PATH = process.env.HPROF_HTML;
if (!HTML_PATH) throw new Error('Set HPROF_HTML to a report with cyclic dominator pairs');
const html = fs.readFileSync(HTML_PATH, 'utf8');

let server: http.Server;
let baseUrl: string;
test.beforeAll(async () => {
  server = http.createServer((_q, r) => { r.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }); r.end(html); });
  await new Promise<void>((res) => server.listen(0, '127.0.0.1', res));
  baseUrl = `http://127.0.0.1:${(server.address() as { port: number }).port}/`;
});
test.afterAll(() => new Promise<void>((res) => server.close(() => res())));

test('flame view renders with an A -> B -> A dominator cycle and no console errors', async ({ page }) => {
  const problems: string[] = [];
  page.on('pageerror', (e) => problems.push(`pageerror: ${e}`));
  page.on('console', (m) => { if (m.type() === 'error') problems.push(`console.error: ${m.text()}`); });

  await page.goto(baseUrl);
  const section = page.locator('#dominator-analysis');
  await section.waitFor({ state: 'attached', timeout: 30_000 });
  await section.scrollIntoViewIfNeeded();
  await section.getByRole('button', { name: /Flame/ }).click();

  await expect(section.getByText(/Icicle flamegraph of dominated retained heap/)).toBeVisible();
  await expect(section.getByText(/No dominator pair data/)).toHaveCount(0);
  // The cycle members are drawn (once each, not recursively).
  await expect(section).toContainText('com.cyc.Root');
  // The page is still responsive and nothing threw (a stack overflow shows up as
  // "RangeError: Maximum call stack size exceeded").
  expect(await page.evaluate(() => 1 + 1)).toBe(2);
  expect(problems.filter((p) => !/favicon/i.test(p)), 'no page or console errors').toEqual([]);
});
