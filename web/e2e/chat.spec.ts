import { composer, connect, expect, line, open, say, test, unique } from './fixtures.ts';

test('joins a channel; messages arrive both ways', async ({ page, server, irc }) => {
  const channel = `#${unique('talk')}`;
  const bob = await irc(unique('bob'), channel);
  await connect(page, server, unique('ann'));
  await open(page, channel);
  await say(page, channel, 'Hello from the browser');
  await bob.expect(/PRIVMSG \S+ :Hello from the browser$/);
  await expect(line(page, 'Hello from the browser')).toHaveCount(1);
  await expect(composer(page, channel)).toHaveValue('');

  await bob.say(channel, 'Hello from IRC');
  await expect(line(page, 'Hello from IRC')).toContainText(bob.nick);
});

test('shows a mention as unread in another conversation', async ({ page, server, irc, isMobile }) => {
  const [one, two] = [`#${unique('one')}`, `#${unique('two')}`];
  const bob = await irc(unique('bob'), one, two);
  const nick = unique('ann');
  await connect(page, server, nick);
  await open(page, one);
  await open(page, two);
  await bob.say(one, `${nick}: are you there?`);
  if (isMobile) await page.getByRole('button', { name: 'Menu' }).first().click();
  await expect(page.locator('.sidebar').getByRole('button', { name: new RegExp(one) }).first()).toContainText('1');
});

test('reacts and replies', async ({ page, server, irc }) => {
  const channel = `#${unique('react')}`;
  const bob = await irc(unique('bob'), channel);
  await connect(page, server, unique('ann'));
  await open(page, channel);
  const id = await bob.say(channel, 'Shall we ship it?');

  const row = line(page, 'Shall we ship it?').first();
  await row.hover();
  await row.getByRole('button', { name: 'React', exact: true }).click();
  await row.locator('.palette button').first().click();
  await bob.expect(new RegExp(`\\+draft/reply=${id}.* TAGMSG|\\+draft/react=.* TAGMSG`));
  await expect(row.locator('.reaction, .reactions button').first()).toBeVisible();

  await row.hover();
  await row.getByRole('button', { name: 'Reply' }).click();
  await expect(composer(page, channel)).toBeFocused();
  await say(page, channel, 'Yes, today');
  await bob.expect(new RegExp(`\\+draft/reply=${id}.* PRIVMSG \\S+ :Yes, today$`));
  await expect(line(page, 'Yes, today')).toContainText('Shall we ship it?');
});

test('loads older messages and searches them', async ({ page, server, irc }) => {
  const channel = `#${unique('hist')}`;
  const bob = await irc(unique('bob'), channel);
  await bob.say(channel, 'The needle is here');
  bob.send(...Array.from({ length: 180 }, (_, i) => `PRIVMSG ${channel} :straw ${i}`));
  await bob.expect(/PRIVMSG \S+ :straw 179$/);

  await connect(page, server, unique('ann'));
  await open(page, channel);
  await expect(line(page, 'straw 179')).toBeVisible();
  await expect(line(page, 'The needle is here')).toHaveCount(0);

  await page.keyboard.press('Control+Shift+F');
  await page.locator('#search-text').fill('needle');
  await page.keyboard.press('Enter');
  const found = page.getByRole('dialog').locator('mark').first();
  await expect(found).toHaveText('needle');
  await found.click();
  // Not loaded here yet: shown with what was said around it.
  await expect(page.locator('.found')).toContainText('The needle is here');
  await expect(page.getByRole('dialog')).toContainText('straw 0');
  await page.keyboard.press('Escape');

  // By scrolling up, page after page, to the very first message.
  const view = page.locator('.scroller');
  await expect(async () => {
    await view.evaluate((el) => (el.scrollTop = 0));
    await expect(line(page, 'The needle is here')).toHaveCount(1, { timeout: 500 });
  }).toPass({ timeout: 20_000 });
});

test('keeps what is typed in each conversation', async ({ page, server }) => {
  const [one, two] = [`#${unique('da')}`, `#${unique('db')}`];
  await connect(page, server, unique('ann'));
  await open(page, one);
  await composer(page, one).fill('half a thought');
  await open(page, two);
  await expect(composer(page, two)).toHaveValue('');
  await open(page, one);
  await expect(composer(page, one)).toHaveValue('half a thought');
});
