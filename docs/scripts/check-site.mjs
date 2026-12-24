/**
 * Check the built documentation in a browser:
 *
 *   node scripts/check-site.mjs [--browser chromium|firefox|webkit] [--dist DIR] [--report FILE]
 *
 * Every page: WCAG 2.2 AA (axe) in the light and the dark theme, no sideways
 * scrolling on a phone, no layout shift, no error in the console, and the
 * size budget. Then what a reader does: search, theme, menu, 404, print.
 * Exits 1 if anything fails; `--report` writes what was measured (JSON).
 */
import { createReadStream, existsSync, readFileSync, readdirSync, statSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { dirname, extname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { createGzip } from 'node:zlib';

import playwright from 'playwright';

import { BUDGET, QUERIES } from './site-checks.mjs';

const docs = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const { values: args } = parseArgs({
  options: {
    browser: { type: 'string', default: 'chromium' },
    dist: { type: 'string', default: join(docs, '.vitepress/dist') },
    report: { type: 'string' },
  },
});
const dist = resolve(args.dist);
const BASE = '/ferrixd/';
const AXE = readFileSync(join(docs, 'node_modules/axe-core/axe.min.js'), 'utf8');
const AXE_TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa', 'best-practice'];

const failures = [];
const fail = (where, what) => {
  failures.push(`${where}: ${what}`);
  console.error(`✗ ${where}: ${what}`);
};

/* ---- the site as GitHub Pages serves it: clean URLs, gzip, 404.html ---- */

const TYPES = { '.html': 'text/html; charset=utf-8', '.js': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml', '.json': 'application/json', '.woff2': 'font/woff2', '.xml': 'application/xml' };
// Fonts, then styles, then scripts, whatever the machine is busy with: what
// moves once the scripts run does so in every run. (A font that comes after
// the text can still change where a line breaks; that is not measured, see
// `fontsFirst`.)
const LATE = { '.css': 100, '.js': 300 };
const isFile = (path) => existsSync(path) && statSync(path).isFile();
const server = createServer((request, response) => {
  const path = decodeURIComponent(new URL(request.url, 'http://site').pathname);
  const local = path.startsWith(BASE) ? join(dist, path.slice(BASE.length)) : '';
  const found = local.startsWith(dist) && [local, `${local}.html`, join(local, 'index.html')].find(isFile);
  const file = found || join(dist, '404.html');
  const type = TYPES[extname(file)] ?? 'application/octet-stream';
  const zip = !file.endsWith('.woff2');
  response.writeHead(found ? 200 : 404, { 'content-type': type, ...(zip ? { 'content-encoding': 'gzip' } : {}) });
  const send = () => {
    const body = createReadStream(file);
    (zip ? body.pipe(createGzip()) : body).pipe(response);
  };
  setTimeout(send, LATE[extname(file)] ?? 0);
});
await new Promise((done) => server.listen(0, '127.0.0.1', done));
const origin = `http://127.0.0.1:${server.address().port}`;
const url = (page) => `${origin}${BASE}${page.replace(/(^|\/)index$/, '$1')}`;

const pages = readdirSync(dist, { recursive: true })
  .map(String)
  .filter((file) => file.endsWith('.html') && file !== '404.html' && !readFileSync(join(dist, file), 'utf8').includes('http-equiv="refresh"'))
  .map((file) => file.slice(0, -5))
  .sort();

/* ---- every page -------------------------------------------------------- */

const browser = await playwright[args.browser].launch();
const measured = {};

/** Hold the styles, and with them the first paint, until the fonts the page
 * preloads are there. A delay alone does not keep that order on a busy machine. */
async function fontsFirst(tab, page) {
  const preloaded = readFileSync(join(dist, `${page}.html`), 'utf8').match(/<link[^>]*rel="preload"[^>]*as="font"/g)?.length ?? 0;
  if (!preloaded) return;
  let missing = preloaded;
  const loaded = new Promise((done) => {
    tab.on('requestfinished', (r) => {
      if (r.url().endsWith('.woff2') && (missing -= 1) === 0) done();
    });
  });
  await tab.route('**/*.css', async (route) => {
    await loaded;
    await route.continue();
  });
}

async function checkPage(page) {
  const context = await browser.newContext({ viewport: { width: 1440, height: 900 }, colorScheme: 'light', reducedMotion: 'reduce', serviceWorkers: 'block' });
  const tab = await context.newPage();
  const problems = [];
  tab.on('console', (m) => m.type() === 'error' && problems.push(m.text()));
  tab.on('pageerror', (e) => problems.push(String(e)));
  let requests = 0;
  tab.on('request', (r) => {
    requests += 1;
    if (!r.url().startsWith(origin) && !r.url().startsWith('data:')) problems.push(`loads ${r.url()} from elsewhere`);
  });
  await tab.addInitScript(() => {
    globalThis.shift = 0;
    try {
      new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) if (!entry.hadRecentInput) globalThis.shift += entry.value;
      }).observe({ type: 'layout-shift', buffered: true });
    } catch {
      /* Chromium only */
    }
  });
  // (Only Chromium measures shifts.)
  if (args.browser === 'chromium') await fontsFirst(tab, page);
  await tab.goto(url(page), { waitUntil: 'networkidle' });
  await tab.evaluate(() => document.fonts.ready);
  const size = await tab.evaluate(() => {
    const all = [...performance.getEntriesByType('navigation'), ...performance.getEntriesByType('resource')];
    // What VitePress prefetches for the links in view is not part of the page
    // (WebKit has no rel=prefetch; there it fetches them).
    const prefetched = new Set([...document.querySelectorAll('link[rel=prefetch]')].map((l) => l.href));
    const ahead = (e) => prefetched.has(e.name) || (/^(?:fetch|xmlhttprequest)$/.test(e.initiatorType) && e.name.endsWith('.js'));
    return { bytes: all.filter((e) => !ahead(e)).reduce((sum, e) => sum + e.encodedBodySize, 0), shift: globalThis.shift };
  });
  const result = { kilobytes: Math.round(size.bytes / 1024), requests, shift: Number((size.shift ?? 0).toFixed(3)) };
  measured[page] = result;
  if (result.kilobytes > BUDGET.kilobytes) fail(page, `${result.kilobytes} KB, the budget is ${BUDGET.kilobytes}`);
  if (result.shift > BUDGET.shift) fail(page, `layout shift ${result.shift}, the budget is ${BUDGET.shift}`);
  await tab.evaluate(AXE);
  for (const theme of ['light', 'dark']) {
    if (theme === 'dark') {
      await tab.emulateMedia({ colorScheme: 'dark' });
      await tab.waitForFunction(() => document.documentElement.classList.contains('dark'));
    }
    const { violations } = await tab.evaluate((tags) => globalThis.axe.run(document, { runOnly: tags, resultTypes: ['violations'] }), AXE_TAGS);
    for (const v of violations) fail(page, `${theme}: ${v.id} (${v.nodes.length}×): ${v.nodes[0].target} — ${v.nodes[0].any[0]?.message ?? v.help}`);
  }
  // A phone, and WCAG 1.4.10: 320 CSS pixels without scrolling sideways.
  await tab.setViewportSize({ width: 320, height: 640 });
  const wide = await tab.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  if (wide > 0) fail(page, `scrolls sideways by ${wide} px at a width of 320`);
  for (const problem of new Set(problems)) fail(page, problem);
  await context.close();
}

const queue = [...pages];
await Promise.all(Array.from({ length: 4 }, async () => {
  for (let page = queue.shift(); page !== undefined; page = queue.shift()) await checkPage(page);
}));

/* ---- what a reader does ------------------------------------------------ */

async function reader(name, options, steps) {
  const context = await browser.newContext({ viewport: { width: 1440, height: 900 }, reducedMotion: 'reduce', ...options });
  const tab = await context.newPage();
  tab.setDefaultTimeout(10_000);
  try {
    await steps(tab);
    console.log(`✓ ${name}`);
  } catch (error) {
    fail(name, String(error.message ?? error).split('\n').slice(0, 3).join(' '));
  }
  await context.close();
}
const expect = (ok, message) => {
  if (!ok) throw new Error(message);
};

const { steps } = await import('./site-checks.mjs');
for (const [name, options, run] of steps({ url, expect, playwright, engine: args.browser, axe: AXE, tags: AXE_TAGS })) await reader(name, options, run);

/* ---- search: the page a query should find is among the first results --- */

const ranks = {};
await reader('search finds the right page', {}, async (tab) => {
  await tab.goto(url('guide/quick-start'), { waitUntil: 'networkidle' });
  await tab.keyboard.press('/');
  const input = tab.locator('#localsearch-input');
  // The first answer comes once the index is loaded.
  await input.fill(QUERIES[0][0]);
  await tab.waitForSelector('.VPLocalSearchBox .result');
  for (const [query, wanted] of QUERIES) {
    await input.fill(query);
    await tab.waitForFunction((q) => document.querySelector('#localsearch-input').value === q, query);
    await tab.waitForTimeout(450);
    const found = await tab.locator('.VPLocalSearchBox .result').evaluateAll((list) => list.map((a) => new URL(a.href).pathname));
    const rank = found.findIndex((path) => path.replace(/\/$/, '') === new URL(url(wanted)).pathname.replace(/\/$/, '')) + 1;
    ranks[query] = rank;
    if (rank === 0 || rank > 3) fail('search', `“${query}”: ${wanted} is ${rank ? `result ${rank}` : 'not found'}`);
  }
});

await browser.close();
server.close();

const all = Object.values(measured);
const max = (key) => Math.max(...all.map((m) => m[key]));
console.log(`${args.browser}: ${pages.length} pages; at most ${max('kilobytes')} KB, ${max('requests')} requests, layout shift ${max('shift')}`);
if (args.report) writeFileSync(args.report, `${JSON.stringify({ browser: args.browser, pages: measured, search: ranks, failures }, null, 2)}\n`);
if (failures.length) {
  console.error(`${failures.length} problems`);
  process.exit(1);
}
