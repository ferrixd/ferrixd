/**
 * Startup, size and rendering of the built client, in Chromium against a
 * real ferrixd (`npm run measure`; `--throttle 4` slows the CPU during
 * startup, `--out` writes the numbers as JSON). Medians of `--rounds` runs. Set
 * FERRIXD_WEB_ROOT to measure another build.
 */

import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { parseArgs } from 'node:util';
import { gzipSync } from 'node:zlib';

import { type Browser, type CDPSession, type Page, chromium } from '@playwright/test';

import { IrcUser } from './irc.ts';
import { Ferrixd } from './server.ts';

const { values: args } = parseArgs({ options: { throttle: { type: 'string', default: '4' }, rounds: { type: 'string', default: '3' }, out: { type: 'string' } } });
const LINES = 200;
/** Said before the first round: in the channel as well. */
const EARLIER = 60;

const median = (list: number[]) => [...list].sort((a, b) => a - b)[Math.floor(list.length / 2)] ?? 0;

/** Gzip bytes of what the chat page loads at startup. */
function bundle(root: string): Record<string, number> {
  const html = readFileSync(join(root, 'index.html'), 'utf8');
  const first = [...html.matchAll(/(?:src|href)="\/(assets\/[^"]+)"/g)].map((m) => m[1]!);
  const size = (names: string[]) => names.reduce((sum, name) => sum + gzipSync(readFileSync(join(root, name))).length, 0);
  const all = readdirSync(join(root, 'assets')).filter((f) => /\.(js|css)$/.test(f)).map((f) => `assets/${f}`);
  return {
    'first load JavaScript (gzip bytes)': size(first.filter((f) => f.endsWith('.js'))),
    'first load CSS (gzip bytes)': size(first.filter((f) => f.endsWith('.css'))),
    'everything (gzip bytes)': size(all),
  };
}

/** Main-thread time `run` costs, in ms (script, style, layout, paint). */
async function busy(cdp: CDPSession, run: () => Promise<void>): Promise<number> {
  const task = async () => (await cdp.send('Performance.getMetrics')).metrics.find((m) => m.name === 'TaskDuration')!.value * 1000;
  const before = await task();
  await run();
  return (await task()) - before;
}

async function round(page: Page, server: Ferrixd, bob: IrcUser, n: number): Promise<Record<string, number>> {
  const out: Record<string, number> = {};
  const cdp = await page.context().newCDPSession(page);
  await cdp.send('Performance.enable');
  await cdp.send('Emulation.setCPUThrottlingRate', { rate: Number(args.throttle) });
  await page.goto(server.url);
  await page.locator('#login-nick').waitFor();
  out['login screen shown (ms)'] = await page.evaluate(() => performance.now());

  await page.locator('#login-nick').fill(`measure${n}`);
  const connected = Date.now();
  await page.locator('#login-panel button[type=submit]').click();
  await page.locator('.state[data-state=connected]').waitFor();
  out['connected after login (ms)'] = Date.now() - connected;

  // The rest at full speed: a slowed CPU would only make the runs longer.
  await cdp.send('Emulation.setCPUThrottlingRate', { rate: 1 });
  const join = page.locator('.sidebar form.quick input').first();
  await join.fill('#load');
  await join.press('Enter');
  await page.locator('.line .body').first().waitFor();
  // Rows appearing one by one, as in a busy channel.
  const last = `end of round ${n}`;
  out[`${LINES} messages arriving (main-thread ms)`] = await busy(cdp, async () => {
    for (let i = 0; i < LINES; i++) bob.send(`PRIVMSG #load :message ${n}/${i} with **bold**, \`code\` and https://example.org/${i}`);
    bob.send(`PRIVMSG #load :${last}`);
    await page.getByText(last, { exact: true }).waitFor();
  });
  // Between two conversations, and back to the long one.
  const channel = page.locator('.sidebar .buffer', { hasText: '#load' }).first();
  const serverBuffer = page.locator('.sidebar .buffer').first();
  await serverBuffer.click();
  const switches: number[] = [];
  for (let i = 0; i < 5; i++) {
    switches.push(
      await busy(cdp, async () => {
        await channel.click();
        await page.getByText(last, { exact: true }).waitFor();
      }),
    );
    await serverBuffer.click();
  }
  // (Each round adds its own.)
  out[`opening a channel with ${EARLIER + LINES} or more messages (main-thread ms)`] = median(switches);
  return out;
}

const server = new Ferrixd(23_900, '');
let browser: Browser | undefined;
try {
  await server.start();
  browser = await chromium.launch();
  const bob = await IrcUser.connect(server.ircPort, 'bob', '#load');
  for (let i = 0; i < EARLIER; i++) bob.send(`PRIVMSG #load :earlier ${i}`);
  const results: Record<string, number>[] = [];
  for (let n = 0; n < Number(args.rounds); n++) {
    const page = await browser.newPage();
    const result = await round(page, server, bob, n);
    console.error(`round ${n + 1}: ${JSON.stringify(result)}`);
    results.push(result);
    await page.close();
  }
  const medians = Object.fromEntries(Object.keys(results[0]!).map((key) => [key, Math.round(median(results.map((r) => r[key]!)))]));
  const root = resolve(process.env.FERRIXD_WEB_ROOT ?? join(import.meta.dirname, '../dist'));
  const report = { browser: `Chromium ${browser.version()}`, startupCpuThrottling: Number(args.throttle), rounds: results.length, ...bundle(root), ...medians };
  console.log(JSON.stringify(report, null, 2));
  if (args.out) writeFileSync(args.out, `${JSON.stringify(report, null, 2)}\n`);
  bob.close();
} finally {
  await browser?.close();
  await server.destroy();
}
