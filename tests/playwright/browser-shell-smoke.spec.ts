/**
 * Playwright smoke test for the hprof-analyzer browser SHELL
 * (dist/hprof-analyzer-browser.html — the self-contained WASM shell).
 *
 * Opens the shell UI and CLICKS EVERY DISTINCT VISIBLE BUTTON AND TAB —
 * setup-modal tabs, welcome-screen mode buttons, install panel, theme
 * toggle, report/shell top bars, terminal action strip, plus anything
 * carrying an `onclick` handler attribute — asserting at every step that
 * the page never crashes:
 *   - no uncaught page exceptions (pageerror)
 *   - no console.error output (favicon/failed-fetch noise filtered)
 *   - no "render-error" boundary triggered
 *
 * ── Sweep budget ─────────────────────────────────────────────────────────
 * CI runs a bounded 5-minute sweep (SWEEP_MINUTES default). Locally:
 *
 *   # CI-equivalent (5 min budget):
 *   npx playwright test browser-shell-smoke.spec.ts
 *
 *   # local, UNLIMITED sweep, headed, live progress:
 *   SWEEP_MINUTES=0 npx playwright test browser-shell-smoke.spec.ts --headed
 *
 *   # a longer bounded run:
 *   SWEEP_MINUTES=15 npx playwright test browser-shell-smoke.spec.ts
 *
 * Progress tracking: every distinct click target is logged via
 * console.log (visible live in the `line` reporter) as
 * `[sweep] n — <key>`, and the final coverage count is printed too.
 */
import { test, expect } from '@playwright/test';
import * as http from 'http';
import * as fs from 'fs';
import * as path from 'path';

const SHELL_PATH =
  process.env.HPROF_SHELL_HTML ??
  path.resolve(__dirname, '..', '..', 'dist', 'hprof-analyzer-browser.html');
const html = fs.readFileSync(SHELL_PATH, 'utf8');

let server: http.Server;
let baseUrl: string;

test.beforeAll(async () => {
  server = http.createServer((_req, res) => {
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
    res.end(html);
  });
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  const addr = server.address() as { port: number };
  baseUrl = `http://127.0.0.1:${addr.port}/`;
});

test.afterAll(() => new Promise<void>(resolve => server.close(() => resolve())));

type ErrorCollector = {
  errors: string[];
  attach: (page: import('@playwright/test').Page) => void;
  assertClean: (context: string) => Promise<void>;
};

/** Collect page exceptions + console errors, filtering known noise. */
function makeCollector(): ErrorCollector {
  const errors: string[] = [];
  return {
    errors,
    attach: (page: import('@playwright/test').Page) => {
      page.on('pageerror', err => errors.push(`pageerror: ${err.message}`));
      page.on('console', msg => {
        if (msg.type() === 'error') {
          const text = msg.text();
          // Noise we accept: missing favicon and failed fetches to a server
          // that is intentionally not running.
          if (
            text.includes('favicon') ||
            text.includes('net::ERR_') ||
            text.includes('Failed to fetch') ||
            text.includes('TypeError: fetch')
          ) {
            return;
          }
          errors.push(`console.error: ${text}`);
        }
      });
      // Auto-dismiss any confirm()/alert() so clicks never hang.
      page.on('dialog', d => d.dismiss().catch(() => {}));
      // Absorb file choosers (open-file buttons) so they don't block.
      page.on('filechooser', () => {});
    },
    assertClean: async (context: string) => {
      expect(errors, `JS errors ${context}:\n${errors.join('\n')}`).toHaveLength(0);
    },
  };
}

async function openShell(page: import('@playwright/test').Page) {
  await page.goto(baseUrl);
  // The shell mounts xterm/wasm asynchronously; the first button in the DOM
  // (setup modal close) may be hidden while the modal is not shown — wait
  // for ATTACHED buttons, not visible ones.
  await page.waitForSelector('button', { state: 'attached', timeout: 30_000 });
  await page.waitForTimeout(800);
}

/// All visible click targets: `<button>` elements AND anything carrying an
/// `onclick` handler attribute (query-list rows, mode cards, tab-like divs).
async function visibleButtons(page: import('@playwright/test').Page) {
  return page
    .locator('button:visible, [onclick]:visible')
    .evaluateAll((els: HTMLElement[]) =>
      els.map((el, i) => ({
        key: `${el.tagName}:${el.id || `#${i}:${el.textContent?.trim().slice(0, 24)}`}`,
        index: i,
      })),
    );
}

// ── Sweep budget ────────────────────────────────────────────────────────────
// CI: default 5-minute budget. Locally: SWEEP_MINUTES=0 disables the budget
// and the per-test timeout for an exhaustive run.
const SWEEP_MINUTES = Number(process.env.SWEEP_MINUTES ?? 5);
const SWEEP_MS = SWEEP_MINUTES > 0 ? SWEEP_MINUTES * 60_000 : 0;
test.setTimeout(SWEEP_MS > 0 ? SWEEP_MS + 60_000 : 0);

test('clicking every distinct button and tab never crashes the shell', async ({ page }) => {
  const collector = makeCollector();
  collector.attach(page);

  await openShell(page);

  // ── 1. Setup modal (if shown): click both tabs, then close ──────────────
  const setupTabs = page.locator('.setup-tab');
  if ((await setupTabs.count()) > 0) {
    const n = await setupTabs.count();
    for (let i = 0; i < n; i++) {
      const tab = setupTabs.nth(i);
      if (await tab.isVisible()) {
        await tab.click({ timeout: 3_000 }).catch(() => {});
        await page.waitForTimeout(200);
      }
    }
    const close = page.locator('#btn-close-setup');
    if ((await close.count()) > 0 && (await close.isVisible())) {
      await close.click({ timeout: 3_000 }).catch(() => {});
      await page.waitForTimeout(300);
    }
  }
  await collector.assertClean('after setup modal');

  // ── 2. Welcome screen: install panel + theme toggle ─────────────────────
  const installToggle = page.locator('#btn-install-toggle');
  if ((await installToggle.count()) > 0 && (await installToggle.isVisible())) {
    await installToggle.click({ timeout: 3_000 }).catch(() => {});
    await page.waitForTimeout(300);
    await installToggle.click({ timeout: 3_000 }).catch(() => {});
    await page.waitForTimeout(300);
  }
  const theme = page.locator('#btn-theme-toggle');
  for (let i = 0; i < 2 && (await theme.count()) > 0; i++) {
    if (await theme.isVisible()) {
      await theme.click({ timeout: 3_000 }).catch(() => {});
      await page.waitForTimeout(150);
    }
  }
  await collector.assertClean('after welcome-screen toggles');

  // ── 3. Budgeted sweep over DISTINCT click targets ────────────────────────
  // Modes change the DOM (welcome → report → shell → redact screens), so
  // re-query every round and track visited targets by stable key.
  const visited = new Set<string>();
  const deadline = SWEEP_MS > 0 ? Date.now() + SWEEP_MS : Number.POSITIVE_INFINITY;
  let clicks = 0;
  for (;;) {
    if (Date.now() >= deadline) {
      console.log(`[sweep] time budget reached after ${clicks} distinct targets`);
      break;
    }
    const targets = await visibleButtons(page);
    const next = targets.find(t => !visited.has(t.key));
    if (!next) {
      console.log(`[sweep] exhausted: no unvisited targets left (${clicks} clicked)`);
      break;
    }
    visited.add(next.key);
    clicks++;
    console.log(`[sweep] ${clicks} — ${next.key}`);
    const target = page.locator('button:visible, [onclick]:visible').nth(next.index);
    try {
      if (await target.isVisible()) {
        await target.click({ timeout: 3_000 }).catch(() => {});
        await page.waitForTimeout(250);
      }
    } catch {
      // Detached / covered — the re-query handles it next round.
    }
    await collector.assertClean(`after clicking "${next.key}"`);
  }

  // ── 4. Final assertions ──────────────────────────────────────────────────
  console.log(`[sweep] done: ${clicks} distinct targets clicked, ${visited.size} visited`);
  expect(clicks, 'the sweep must have clicked something').toBeGreaterThan(0);
  expect(
    await page.locator('.render-error').count(),
    'render-error boundary triggered during the sweep',
  ).toBe(0);
  expect(
    (await page.locator('button').count()),
    'page lost all buttons — likely crashed',
  ).toBeGreaterThan(0);
  await collector.assertClean('final state');
});

test('theme toggle keeps the page interactive', async ({ page }) => {
  const collector = makeCollector();
  collector.attach(page);
  await openShell(page);
  const theme = page.locator('#btn-theme-toggle').first();
  await expect(theme).toBeAttached();
  const before = await page.locator('html').getAttribute('data-theme');
  await theme.click({ timeout: 3_000 }).catch(() => {});
  await page.waitForTimeout(150);
  const after = await page.locator('html').getAttribute('data-theme');
  expect(after).not.toBe(before);
  await theme.click({ timeout: 3_000 }).catch(() => {});
  await page.waitForTimeout(150);
  await collector.assertClean('after theme toggling');
});
