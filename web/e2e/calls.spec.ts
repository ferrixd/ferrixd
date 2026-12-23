import AxeBuilder from '@axe-core/playwright';
import type { Browser, BrowserContextOptions, Page } from '@playwright/test';

import { connect, expect, open, test, unique } from './fixtures.ts';
import type { Ferrixd } from './server.ts';

/* Calls between real browsers with a synthetic camera and microphone.
 * WebKit has neither in its test builds, so there only the way without
 * devices is tested. */
test.use({
  launchOptions: async ({ browserName }, use) =>
    use(
      browserName === 'chromium'
        ? { args: ['--use-fake-device-for-media-stream', '--use-fake-ui-for-media-stream', '--auto-select-desktop-capture-source=Entire screen'] }
        : browserName === 'firefox'
          ? { firefoxUserPrefs: { 'media.navigator.streams.fake': true, 'media.navigator.permission.disabled': true, 'media.peerconnection.ice.loopback': true, 'media.peerconnection.ice.obfuscate_host_addresses': false } }
          : {},
    ),
});

async function person(browser: Browser, server: Ferrixd, nick: string, options: BrowserContextOptions = {}): Promise<Page> {
  const context = await browser.newContext({ locale: 'en-US', ...options });
  const page = await context.newPage();
  await connect(page, server, nick);
  return page;
}

/** The pictures that really move: decoded frames, not just an element. */
const playing = (page: Page) =>
  page.evaluate(() => [...document.querySelectorAll<HTMLVideoElement>('.call-panel .tile:not(.self) video')].filter((v) => v.videoWidth > 0 && v.currentTime > 0).length);

test.describe('with camera and microphone', () => {
  test.skip(({ browserName }) => browserName === 'webkit', 'WebKit test builds have no synthetic devices');

  test('a channel call: join, talk, raise a hand, share the screen, leave', async ({ browser, server, browserName }) => {
    test.slow();
    const channel = `#${unique('call')}`;
    const ann = await person(browser, server, unique('ann'));
    const ben = await person(browser, server, unique('ben'));
    for (const page of [ann, ben]) await open(page, channel);

    await ann.getByRole('button', { name: 'Start a video call in this channel' }).click();
    // The preview shows a picture and that the microphone works.
    await expect.poll(() => ann.locator('.call-preview video').evaluate((v: HTMLVideoElement) => v.videoWidth)).toBeGreaterThan(0);
    await expect(ann.locator('.mic-level')).toContainText('Your microphone works');
    await ann.getByRole('button', { name: 'Start call' }).click();
    await ben.locator('.join-call').click();
    await ben.getByRole('button', { name: 'Join', exact: true }).click();
    for (const page of [ann, ben]) await expect.poll(() => playing(page), { timeout: 20_000 }).toBe(1);

    await ben.getByRole('button', { name: 'Raise your hand' }).click();
    await expect(ann.locator('.tile.raised')).toBeVisible();
    await ben.keyboard.press('Alt+m');
    await expect(ben.getByRole('button', { name: 'Unmute' })).toBeVisible();
    await expect(ann.locator('.tile:not(.self) .tile-state .icon').first()).toBeVisible();

    if (browserName === 'chromium') {
      await ann.keyboard.press('Alt+s');
      await expect(ben.locator('.tile.screen.focused')).toBeVisible();
      await ann.keyboard.press('Alt+s');
      await expect(ben.locator('.tile.screen')).toHaveCount(0);
    }
    const { violations } = await new AxeBuilder({ page: ann }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa']).analyze();
    expect(violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')} ${n.failureSummary}`))).toEqual([]);

    await ben.getByRole('button', { name: 'Leave call' }).click();
    await expect(ben.locator('.call-panel')).toBeHidden();
    await expect(ann.locator('.tile:not(.self)')).toHaveCount(0);
    for (const page of [ann, ben]) await page.context().close();
  });

  test('a direct call: ring, answer, hang up', async ({ browser, server }) => {
    test.slow();
    const [annName, benName] = [unique('ann'), unique('ben')];
    const ann = await person(browser, server, annName);
    const ben = await person(browser, server, benName);
    await open(ann, benName);
    await ann.getByRole('button', { name: 'Start audio call' }).click();
    await ann.getByRole('button', { name: `Call ${benName}` }).click();
    await expect(ann.locator('.call-waiting')).toBeVisible();
    const ringing = ben.getByRole('alertdialog');
    await expect(ringing).toContainText(annName);
    await ringing.getByRole('button', { name: /^Accept/ }).first().click();
    await expect(ann.locator('.call-waiting')).toBeHidden();
    await expect(ann.locator('.call-panel')).toHaveAttribute('data-status', 'connected', { timeout: 20_000 });
    for (const page of [ann, ben]) await expect(page.locator('.call-lock')).toHaveClass(/\bon\b/);
    await ann.getByRole('button', { name: 'Hang up' }).click();
    await expect(ben.locator('.call-panel')).toBeHidden();
    for (const page of [ann, ben]) await page.context().close();
  });

  for (const [name, viewport] of Object.entries({ 'phone, upright': { width: 390, height: 780 }, 'phone, on its side': { width: 780, height: 360 }, tablet: { width: 820, height: 1180 } })) {
    test(`all call controls fit and are large enough (${name})`, async ({ browser, server }) => {
      const channel = `#${unique('fit')}`;
      const page = await person(browser, server, unique('ann'), { viewport });
      await open(page, channel);
      await page.getByRole('button', { name: 'Start a video call in this channel' }).click();
      await page.getByRole('button', { name: 'Start call' }).click();
      const controls = page.locator('.call-controls button:visible');
      await expect(controls.last()).toBeInViewport({ ratio: 1 });
      const boxes = await controls.evaluateAll((all) => all.map((b) => b.getBoundingClientRect()).map(({ x, y, right, bottom, width, height }) => ({ x, y, right, bottom, width, height })));
      expect(boxes.length).toBeGreaterThanOrEqual(5);
      for (const box of boxes) {
        expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
        expect(box.x).toBeGreaterThanOrEqual(0);
        expect(box.right).toBeLessThanOrEqual(viewport.width);
        expect(box.bottom).toBeLessThanOrEqual(viewport.height);
      }
      await page.context().close();
    });
  }
});

test('without a microphone one can still join, and is told why', async ({ browser, server }) => {
  const channel = `#${unique('listen')}`;
  const page = await person(browser, server, unique('ann'));
  await page.evaluate(() => {
    const denied = () => Promise.reject(new DOMException('no', 'NotAllowedError'));
    if (navigator.mediaDevices) navigator.mediaDevices.getUserMedia = denied;
    else Object.defineProperty(navigator, 'mediaDevices', { value: { getUserMedia: denied, enumerateDevices: async () => [], addEventListener: () => undefined } });
  });
  await open(page, channel);
  await page.getByRole('button', { name: 'Start a call in this channel' }).click();
  await expect(page.locator('.call-preview [role=alert]')).toContainText(/denied|blocked|allow/i);
  await expect(page.locator('.call-preview').getByRole('button', { name: 'Try again' })).toBeVisible();
  await page.getByRole('button', { name: 'Start call' }).click();
  await expect(page.locator('.call-panel')).toBeVisible();
  await page.context().close();
});
