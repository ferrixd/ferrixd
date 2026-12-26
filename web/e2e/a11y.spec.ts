import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';

import { composer, connect, expect, keysPublished, line, open, register, say, test, unique } from './fixtures.ts';
import { Ferrixd } from './server.ts';

/** WCAG 2.0, 2.1 and 2.2, levels A and AA, as far as a machine can tell. */
async function audit(page: Page, what: string): Promise<void> {
  // Colours are measured as they end up, not half way through a transition.
  await page.evaluate(() => Promise.all(document.getAnimations().filter((a) => a.effect?.getTiming().iterations !== Infinity).map((a) => a.finished.catch(() => undefined))));
  const { violations } = await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa']).analyze();
  const found = violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}: ${n.failureSummary?.split('\n').slice(1).join(' ')}`));
  expect(found, what).toEqual([]);
}

for (const scheme of ['light', 'dark'] as const) {
  test(`every main view passes the WCAG 2.2 AA rules (${scheme})`, async ({ page, server, irc, isMobile }) => {
    test.slow();
    await page.emulateMedia({ colorScheme: scheme });
    await page.goto(server.url);
    await expect(page.locator('#login-nick')).toBeVisible();
    await audit(page, 'login');
    await page.getByRole('tab', { name: 'Create an account' }).click();
    await audit(page, 'registration');

    const channel = `#${unique('axe')}`;
    const nick = unique('ann');
    const bob = await irc(unique('bob'), channel);
    await bob.say(channel, 'Plain, *bold*, `code`, \x0304red\x03 and https://example.org/a/link');
    const first = await bob.say(channel, 'A question?');
    await bob.say(channel, 'An answer', `+draft/reply=${first}`);
    bob.send(`@+draft/react=👍;+draft/reply=${first} TAGMSG ${channel}`);
    await connect(page, server, nick);
    await audit(page, 'welcome');
    await open(page, channel);
    await bob.say(channel, `${nick}: a mention`);
    await expect(line(page, 'a mention')).toBeVisible();
    await composer(page, channel).fill('typing');
    await audit(page, 'conversation');
    if (isMobile) {
      await page.getByRole('button', { name: 'Menu' }).first().click();
      await audit(page, 'sidebar');
      await page.keyboard.press('Escape');
    }

    await page.keyboard.press('Control+Shift+F');
    await page.locator('#search-text').fill('question');
    await page.keyboard.press('Enter');
    await expect(page.getByRole('dialog').locator('mark')).toBeVisible();
    await audit(page, 'search');
    await page.keyboard.press('Escape');
    await page.keyboard.press('Control+k');
    await audit(page, 'switcher');
    await page.keyboard.press('Escape');
    await page.keyboard.press('Control+/');
    await audit(page, 'shortcuts');
    await page.keyboard.press('Escape');

    // Where one is an operator, there is more.
    const own = `#${unique('own')}`;
    await open(page, own);
    bob.send(`JOIN ${own}`);
    await page.getByRole('button', { name: 'Channel settings' }).click();
    await expect(page.getByText('Nobody.')).toBeVisible();
    await audit(page, 'channel settings');
    await page.keyboard.press('Escape');
    if (isMobile) await page.getByRole('button', { name: 'Members' }).click();
    await page.locator('.members').getByRole('button', { name: bob.nick }).click();
    await audit(page, 'profile card');
    await page.keyboard.press('Escape');
    await composer(page, own).fill('/list ');
    await composer(page, own).press('Enter');
    await expect(page.locator('.channel-entry').first()).toBeVisible();
    await audit(page, 'channels');
    await page.keyboard.press('Escape');

    await page.keyboard.press('Control+,');
    const tabs = page.getByRole('dialog').getByRole('tab');
    for (let i = 0; i < (await tabs.count()); i++) {
      await tabs.nth(i).click();
      await audit(page, `settings ${await tabs.nth(i).textContent()}`);
    }
  });
}

test('everything can be done from the keyboard alone', async ({ page, server, irc, isMobile }) => {
  test.skip(isMobile, 'phones have no keyboard');
  const channel = `#${unique('keys')}`;
  const bob = await irc(unique('bob'), channel);
  await bob.say(channel, 'first message');
  await bob.say(channel, 'second message');

  await page.goto(server.url);
  await page.locator('#login-nick').focus();
  await page.keyboard.type(unique('ann'));
  await page.keyboard.press('Enter');
  await expect(page.getByRole('heading', { name: /^Welcome to/ })).toBeVisible();
  await page.keyboard.press('Control+k');
  await page.keyboard.type(channel);
  await page.keyboard.press('Enter');
  await expect(composer(page, channel)).toBeFocused();
  await expect(line(page, 'second message')).toBeVisible();

  // Back to the messages, up one, and reply to it.
  await line(page, 'second message').focus();
  await page.keyboard.press('ArrowUp');
  await expect(line(page, 'first message')).toBeFocused();
  await line(page, 'first message').getByRole('button', { name: 'Reply' }).focus();
  await page.keyboard.press('Enter');
  await expect(composer(page, channel)).toBeFocused();
  await page.keyboard.type('by keyboard');
  await page.keyboard.press('Enter');
  await bob.expect(/\+draft\/reply=\S+ .*PRIVMSG \S+ :by keyboard$/);

  // Dialogs keep the focus inside, close with Escape and give it back.
  await composer(page, channel).focus();
  await page.keyboard.press('Control+,');
  for (let i = 0; i < 25; i++) {
    await page.keyboard.press('Tab');
    expect(await page.evaluate(() => !!document.activeElement?.closest('dialog'))).toBe(true);
  }
  await page.keyboard.press('Escape');
  await expect(composer(page, channel)).toBeFocused();
});

test('new messages are read out, old ones are not', async ({ page, server, irc }) => {
  const channel = `#${unique('sr')}`;
  const bob = await irc(unique('bob'), channel);
  await bob.say(channel, 'an old message');
  await connect(page, server, unique('ann'));
  await open(page, channel);
  await expect(line(page, 'an old message')).toBeVisible();
  const announcer = page.locator('.pane .sr-only[aria-live]');
  await expect(announcer).not.toContainText('an old message');
  await bob.say(channel, 'a new message');
  await expect(announcer).toContainText('a new message');
});

test('works at 200 % text size and at a width of 320 pixels', async ({ page, server, isMobile }) => {
  test.skip(isMobile, 'sets its own size');
  await page.setViewportSize({ width: 320, height: 640 });
  await connect(page, server, unique('ann'));
  const channel = `#${unique('wide')}`;
  await page.locator('html').evaluate((el) => (el.style.fontSize = '200%'));
  await open(page, channel);
  await composer(page, channel).fill('a text');
  await expect(page.getByRole('button', { name: 'Send', exact: true })).toBeInViewport();
  expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBeLessThanOrEqual(0);
});

for (const scheme of ['light', 'dark'] as const) {
  test(`encrypted conversations pass the WCAG 2.2 AA rules (${scheme})`, async ({ browser, isMobile }, info) => {
    test.slow();
    const server = new Ferrixd(25900 + info.parallelIndex * 20 + (scheme === 'dark' ? 10 : 0), '\n[e2ee]\nenabled = true\n');
    await server.start();
    try {
      const [a, b] = [unique('alice'), unique('bob')];
      const pages: Page[] = [];
      let keys = '';
      for (const account of [a, b]) {
        const page = await (await browser.newContext({ colorScheme: scheme })).newPage();
        await register(page, server, account, 'correct horse battery');
        await expect(page.getByText('Account registered and logged in')).toBeVisible();
        keys = await keysPublished(server, account);
        pages.push(page);
      }
      const [alice, bob] = pages as [Page, Page];
      await open(alice, b);
      await alice.getByRole('button', { name: 'Not encrypted. Details' }).click();
      await audit(alice, 'encryption, off');
      await alice.getByRole('switch', { name: 'Encrypt messages here' }).check();
      await expect(alice.locator('.reader')).toHaveCount(1);
      await audit(alice, 'encryption, on');
      await alice.getByRole('button', { name: 'Compare keys' }).click();
      await expect(alice.locator('.safety-number')).toBeVisible();
      await audit(alice, 'safety number');
      await alice.getByRole('button', { name: 'The numbers are the same' }).click();
      await expect(alice.locator('.safety-number')).toHaveCount(0);
      await alice.keyboard.press('Escape');
      await say(alice, b, 'encrypted');
      await expect(line(alice, 'encrypted').locator('.crypt-mark')).toBeVisible();
      bob.on('dialog', (d) => void d.accept());
      if (isMobile) await bob.getByRole('button', { name: 'Menu' }).first().click();
      await bob.getByRole('button', { name: 'Settings', exact: true }).click();
      await bob.getByRole('tab', { name: 'Security' }).click();
      await expect(bob.locator('.crypt-device')).toHaveCount(1);
      await audit(bob, 'encryption settings');
      await bob.getByRole('button', { name: 'Start over with a new key' }).click();
      await keysPublished(server, b, keys);
      await expect(alice.locator('.crypt-note')).toBeVisible();
      await audit(alice, 'a changed key');
    } finally {
      await server.destroy();
    }
  });
}
