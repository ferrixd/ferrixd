/**
 * Calls over networks of different quality, in Chromium against a real
 * ferrixd (`npm run media`): how long the setup takes, what arrives, how a
 * call comes back after a change of network, and what it costs.
 *
 * `--only networks|reconnect|load`, `--seconds` per measurement, `--out`
 * writes the numbers as JSON. The network is simulated (`network.ts`), the
 * camera shows a noisy 720p test film (needs ffmpeg; without it, Chromium's
 * own simple pattern, which costs far fewer bits).
 */

import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { cpus, tmpdir } from 'node:os';
import { join } from 'node:path';
import { parseArgs } from 'node:util';

import { type Browser, type Page, chromium } from '@playwright/test';

import { Network, type Profile } from './network.ts';
import { Ferrixd } from './server.ts';

const { values: args } = parseArgs({ options: { only: { type: 'string', default: '' }, seconds: { type: 'string', default: '10' }, out: { type: 'string' }, port: { type: 'string', default: '24600' } } });
const SECONDS = Number(args.seconds);
const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));
const wants = (part: string) => !args.only || args.only === part;

const PROFILES: Record<string, Profile> = {
  'local network': { delay: 1, jitter: 0, loss: 0, kbps: 100_000 },
  'home broadband': { delay: 15, jitter: 3, loss: 0.001, kbps: 20_000 },
  'busy Wi-Fi': { delay: 25, jitter: 20, loss: 0.02, kbps: 5_000 },
  'mobile, 4G': { delay: 40, jitter: 15, loss: 0.01, kbps: 3_000 },
  'mobile, 3G': { delay: 100, jitter: 30, loss: 0.02, kbps: 750 },
  'very slow': { delay: 150, jitter: 40, loss: 0.03, kbps: 250 },
  '10 % packet loss': { delay: 40, jitter: 10, loss: 0.1, kbps: 3_000 },
};

const work = mkdtempSync(join(tmpdir(), 'ferrixd-media-'));
const film = join(work, 'film.y4m');
spawnSync('ffmpeg', ['-loglevel', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=1280x720:r=30:d=2,noise=alls=8:allf=t', '-pix_fmt', 'yuv420p', film]);

const options = {
  args: ['--use-fake-device-for-media-stream', '--use-fake-ui-for-media-stream', '--disable-features=WebRtcHideLocalIpsWithMdns', ...(existsSync(film) ? [`--use-file-for-fake-video-capture=${film}`] : [])],
};
const launch = () => chromium.launch(options);

const server = new Ferrixd(Number(args.port), 'mesh_max_participants = 8');
let count = 0;

async function person(browser: Browser, network: Network, channel: string): Promise<Page> {
  const context = await browser.newContext({ locale: 'en-US', permissions: ['microphone', 'camera'], viewport: { width: 1280, height: 800 } });
  await network.attach(context);
  const page = await context.newPage();
  await page.goto(server.url);
  await page.locator('#login-nick').fill(`media${count++}`);
  await page.locator('#login-panel button[type=submit]').click();
  await page.locator('.welcome').waitFor();
  await page.keyboard.press('Control+k');
  await page.locator('.switcher-input').fill(channel);
  await page.keyboard.press('Enter');
  await page.locator('.composer textarea').waitFor();
  return page;
}

const others = '.call-panel .tile:not(.self) video';

/** A call of `size` people in one channel; the milliseconds until each one
 * who joined saw a moving picture of everybody. */
async function call(browser: Browser, network: Network, size: number): Promise<{ pages: Page[]; setup: number[] }> {
  const channel = `#media${count}`;
  const pages: Page[] = [];
  for (let i = 0; i < size; i++) pages.push(await person(browser, network, channel));
  const setup: number[] = [];
  for (const [i, page] of pages.entries()) {
    if (i === 0) await page.getByRole('button', { name: 'Start a video call in this channel' }).click();
    else await page.locator('.join-call').click();
    const go = page.getByRole('button', { name: i === 0 ? 'Start call' : 'Join', exact: true });
    await page.waitForFunction(() => (document.querySelector<HTMLVideoElement>('.call-preview video')?.videoWidth ?? 0) > 0);
    const from = Date.now();
    await go.click();
    if (i > 0) {
      await page.waitForFunction(([q, n]) => [...document.querySelectorAll<HTMLVideoElement>(q as string)].filter((v) => v.videoWidth > 0 && v.currentTime > 0).length === n, [others, i] as const, { polling: 20, timeout: 60_000 });
      setup.push(Date.now() - from);
    }
  }
  return { pages, setup };
}

/** Totals of what a page received and sent, over all its connections
 * (`videos`: how many pictures it receives). */
const totals = (page: Page) =>
  page.evaluate(async () => {
    const out: Record<string, number> = { videos: 0, frames: 0, dropped: 0, freezes: 0, frozen: 0, width: 0, height: 0, bytesIn: 0, bytesOut: 0, samples: 0, concealed: 0, packets: 0, lost: 0, buffer: 0, emitted: 0, rtt: 0 };
    const add = (key: string, value: unknown) => (out[key] = (out[key] ?? 0) + (Number(value) || 0));
    for (const pc of (window as unknown as { __connections: RTCPeerConnection[] }).__connections) {
      if (pc.connectionState === 'closed') continue;
      for (const s of (await pc.getStats()).values() as Iterable<Record<string, unknown>>) {
        if (s.type === 'inbound-rtp') {
          add('bytesIn', s.bytesReceived);
          add('packets', s.packetsReceived);
          add('lost', s.packetsLost);
          if (s.kind === 'video') {
            add('videos', s.framesDecoded ? 1 : 0);
            add('frames', s.framesDecoded);
            add('dropped', s.framesDropped);
            add('freezes', s.freezeCount);
            add('frozen', s.totalFreezesDuration);
            if (Number(s.frameHeight) > out.height!) [out.width, out.height] = [Number(s.frameWidth), Number(s.frameHeight)];
          } else {
            add('samples', s.totalSamplesReceived);
            add('concealed', s.concealedSamples);
            add('buffer', s.jitterBufferDelay);
            add('emitted', s.jitterBufferEmittedCount);
          }
        } else if (s.type === 'outbound-rtp') add('bytesOut', s.bytesSent);
        else if (s.type === 'candidate-pair' && s.nominated && s.state === 'succeeded') out.rtt = Math.max(out.rtt!, Number(s.currentRoundTripTime) || 0);
      }
    }
    return out;
  });

const round = (value: number, digits = 0) => Number(value.toFixed(digits));

async function quality(page: Page): Promise<Record<string, number | string>> {
  const a = await totals(page);
  const from = Date.now();
  await wait(SECONDS * 1000);
  const b = await totals(page);
  const s = (Date.now() - from) / 1000;
  const d = (key: string) => b[key]! - a[key]!;
  return {
    'round trip (ms)': round(b.rtt! * 1000),
    'video size': `${b.width}x${b.height}`,
    'video frames per second': round(d('frames') / s, 1),
    // Of one picture, on average.
    'video frozen (share of time, %)': round((d('frozen') / s / Math.max(1, b.videos!)) * 100, 1),
    'audio concealed (%)': round((d('concealed') / Math.max(1, d('samples'))) * 100, 1),
    'audio buffer (ms)': round((d('buffer') / Math.max(1, d('emitted'))) * 1000),
    'received (kbit/s)': round((d('bytesIn') * 8) / s / 1000),
    'sent (kbit/s)': round((d('bytesOut') * 8) / s / 1000),
    'packets lost (%)': round((d('lost') / Math.max(1, d('packets') + d('lost'))) * 100, 1),
  };
}

/** CPU seconds the process `root` and all below it have used (Linux). */
function cpuOf(root: number): number {
  const all = new Map<number, { parent: number; ticks: number }>();
  for (const pid of readdirSync('/proc').filter((name) => /^\d+$/.test(name))) {
    try {
      const stat = readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ').at(-1)!.split(' ');
      all.set(Number(pid), { parent: Number(stat[1]), ticks: Number(stat[11]) + Number(stat[12]) });
    } catch {
      // It ended meanwhile.
    }
  }
  const below = (pid: number): boolean => pid === root || (all.has(pid) && below(all.get(pid)!.parent));
  return [...all].filter(([pid]) => below(pid)).reduce((sum, [, p]) => sum + p.ticks, 0) / 100;
}

const result: Record<string, unknown> = {};

async function networks(): Promise<void> {
  const rows: Record<string, unknown> = {};
  for (const [name, profile] of Object.entries(PROFILES)) {
    const browser = await launch();
    const network = new Network(profile);
    try {
      const { pages, setup } = await call(browser, network, 2);
      // The bandwidth estimate needs some seconds to settle.
      await wait(8000);
      rows[name] = { 'picture after (ms)': setup[0], ...(await quality(pages[1]!)) };
    } catch (e) {
      rows[name] = { failed: String(e).split('\n')[0] };
    }
    console.error(name, JSON.stringify(rows[name]));
    await browser.close();
    await network.close();
  }
  result.networks = rows;
}

/** Until frames flow again both ways for good, in ms after `from`: the
 * start of the first two seconds without a gap of half a second. (What was
 * under way or buffered when the network went does not count.) */
async function flowing(pages: Page[], from: number): Promise<number> {
  const GAP = 500;
  const STEADY = 2000;
  const last = pages.map(() => ({ frames: -1, at: from }));
  let since = from;
  while (Date.now() - from < 60_000) {
    await Promise.all(
      pages.map(async (page, i) => {
        const { frames } = await totals(page);
        const now = Date.now();
        if (frames! > last[i]!.frames) {
          if (now - last[i]!.at > GAP) since = Math.max(since, now);
          last[i] = { frames: frames!, at: now };
        }
      }),
    );
    const now = Date.now();
    if (last.every((l) => now - l.at < GAP) && now - since > STEADY) return since - from;
    await wait(50);
  }
  throw new Error('did not come back within a minute');
}

async function reconnect(): Promise<void> {
  const rows: Record<string, unknown> = {};
  for (const [name, act] of Object.entries({
    'interrupted for 2 seconds': async (network: Network) => {
      network.down = true;
      await wait(2000);
      network.down = false;
    },
    'interrupted for 10 seconds': async (network: Network) => {
      network.down = true;
      await wait(10_000);
      network.down = false;
    },
    'new network, announced by the browser': async (network: Network, pages: Page[]) => {
      await network.change();
      await pages[1]!.evaluate(() => window.dispatchEvent(new Event('online')));
    },
    'new network, not announced': async (network: Network) => network.change(),
  })) {
    const browser = await launch();
    const network = new Network(PROFILES['mobile, 4G']!);
    try {
      const { pages } = await call(browser, network, 2);
      await wait(4000);
      await act(network, pages);
      rows[name] = { 'pictures again after (ms)': await flowing(pages, Date.now()), 'still the same call': (await pages[1]!.locator('.call-panel').getAttribute('data-status')) !== null };
    } catch (e) {
      rows[name] = { failed: String(e).split('\n')[0] };
    }
    console.error(name, JSON.stringify(rows[name]));
    await browser.close();
    await network.close();
  }
  result.reconnect = rows;
}

async function load(): Promise<void> {
  const rows: Record<string, unknown> = {};
  for (const size of [2, 3, 4, 6]) {
    // A browser of its own for the person measured, so its CPU is known.
    const process = await chromium.launchServer(options);
    const mine = await chromium.connect(process.wsEndpoint());
    const rest = await launch();
    const network = new Network(PROFILES['home broadband']!);
    try {
      const channel = `#load${size}`;
      const pages: Page[] = [];
      for (let i = 0; i < size; i++) pages.push(await person(i === 0 ? mine : rest, network, channel));
      for (const [i, page] of pages.entries()) {
        if (i === 0) await page.getByRole('button', { name: 'Start a video call in this channel' }).click();
        else await page.locator('.join-call').click();
        await page.getByRole('button', { name: i === 0 ? 'Start call' : 'Join', exact: true }).click();
        await page.locator('.call-panel .tile').nth(i).waitFor();
      }
      await wait(8000);
      const pid = process.process().pid!;
      const cpu = cpuOf(pid);
      const from = Date.now();
      const numbers = await quality(pages[0]!);
      rows[`${size} people`] = {
        'CPU of one browser (% of one core)': round(((cpuOf(pid) - cpu) / ((Date.now() - from) / 1000)) * 100),
        'JavaScript memory (MB)': round((await pages[0]!.evaluate(() => (performance as unknown as { memory: { usedJSHeapSize: number } }).memory.usedJSHeapSize)) / 1e6, 1),
        ...numbers,
      };
    } catch (e) {
      rows[`${size} people`] = { failed: String(e).split('\n')[0] };
    }
    console.error(`${size} people`, JSON.stringify(rows[`${size} people`]));
    await mine.close();
    await process.close();
    await rest.close();
    await network.close();
  }
  result.load = rows;
}

await server.start();
try {
  result.about = { browser: await launch().then(async (b) => { const v = `Chromium ${b.version()}`; await b.close(); return v; }), cores: cpus().length, cpu: cpus()[0]?.model, camera: existsSync(film) ? '1280x720, 30 frames per second, noisy film' : 'built-in pattern', profiles: PROFILES, seconds: SECONDS };
  if (wants('networks')) await networks();
  if (wants('reconnect')) await reconnect();
  if (wants('load')) await load();
} finally {
  await server.destroy();
  rmSync(work, { recursive: true, force: true });
}
const text = `${JSON.stringify(result, null, 2)}\n`;
if (args.out) writeFileSync(args.out, text);
else console.log(text);
process.exit(0);
