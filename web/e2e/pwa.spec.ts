import { connect, expect, test, unique } from './fixtures.ts';

test('can be installed: manifest and icons', async ({ page, server }) => {
  await page.goto(server.url);
  const href = await page.locator('link[rel=manifest]').getAttribute('href');
  const manifest = (await (await page.request.get(new URL(href!, server.url).href)).json()) as { id: string; display: string; icons: { src: string; sizes: string; type: string; purpose: string }[] };
  expect(manifest).toMatchObject({ id: '/', display: 'standalone' });
  expect(manifest.icons.some((i) => i.sizes === '512x512' && i.purpose === 'maskable')).toBe(true);
  const icons = [...manifest.icons, { src: '/apple-touch-icon.png', sizes: '180x180', type: 'image/png' }, { src: '/badge-96.png', sizes: '96x96', type: 'image/png' }];
  for (const icon of icons) {
    const response = await page.request.get(new URL(icon.src, server.url).href);
    expect(response.headers()['content-type'], icon.src).toContain(icon.type);
    if (icon.sizes === 'any') continue;
    const size = await page.evaluate(async (src) => {
      const image = new Image();
      image.src = src;
      await image.decode();
      return `${image.naturalWidth}x${image.naturalHeight}`;
    }, icon.src);
    expect(size, icon.src).toBe(icon.sizes);
  }
});

test('starts without a network, and connects once there is one', async ({ page, server, browserName }) => {
  test.skip(browserName !== 'chromium', 'Playwright drives service workers in Chromium only');
  await connect(page, server, unique('ann'));
  await page.evaluate(() => navigator.serviceWorker.ready);
  // The second visit is served (and cached) through the worker.
  await page.reload();
  await expect(page.locator('#login-panel, .shell')).toBeVisible();
  await expect.poll(() => page.evaluate(() => !!navigator.serviceWorker.controller)).toBe(true);
  await page.reload();
  await expect(page.locator('#login-panel, .shell')).toBeVisible();
  await server.stop();
  await page.reload();
  await expect(page.locator('#login-panel, .shell')).toBeVisible();
  await server.start();
  await page.reload();
  await connect(page, server, unique('ann'));
});
