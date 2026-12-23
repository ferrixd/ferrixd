import { composer, connect, expect, line, open, say, test, unique } from './fixtures.ts';

test.skip(({ isMobile }) => !isMobile, 'for phones');

test('moves between conversations with the drawer', async ({ page, server }) => {
  const [one, two] = [`#${unique('ma')}`, `#${unique('mb')}`];
  await connect(page, server, unique('ann'));
  await open(page, one);
  await open(page, two);
  await page.getByRole('button', { name: 'Menu' }).first().tap();
  const entry = page.locator('.sidebar').getByRole('button', { name: new RegExp(one) }).first();
  await expect(entry).toBeInViewport();
  await entry.tap();
  await expect(composer(page, one)).toBeVisible();
  await expect(entry).not.toBeInViewport();
});

test('message actions are reachable by touch, and large enough', async ({ page, server }) => {
  const channel = `#${unique('mt')}`;
  await connect(page, server, unique('ann'));
  await open(page, channel);
  await say(page, channel, 'touch me');
  // Delivered: until then the row offers nothing.
  await expect(page.locator('.line[data-key]').filter({ hasText: 'touch me' })).toBeVisible();
  await line(page, 'touch me').tap();
  const reply = line(page, 'touch me').getByRole('button', { name: 'Reply' });
  await expect(reply).toBeVisible();
  const box = (await reply.boundingBox())!;
  // WCAG 2.2 asks for 24 pixels; fingers prefer more.
  expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(36);
});

test('nothing is wider than the screen', async ({ page, server, irc }) => {
  const channel = `#${unique('mw')}`;
  const bob = await irc(unique('bob'), channel);
  await bob.say(channel, `https://example.org/${'long'.repeat(60)}`);
  await connect(page, server, unique('ann'));
  await open(page, channel);
  await expect(line(page, 'longlong')).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBeLessThanOrEqual(0);
});
