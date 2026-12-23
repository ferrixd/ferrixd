import { composer, connect, expect, line, open, register, say, test, unique } from './fixtures.ts';
import { IrcUser } from './irc.ts';

test('comes back after a server restart, without losing anything', async ({ page, server, context }) => {
  const channel = `#${unique('back')}`;
  await register(page, server, unique('ann'), 'correct horse battery staple', true);
  await open(page, channel);
  await say(page, channel, 'before the restart');
  await expect(line(page, 'before the restart')).toBeVisible();
  await composer(page, channel).fill('still typing');

  await server.stop();
  await expect(page.locator('.offline-note')).toBeVisible();
  // One can go on reading and typing.
  await expect(composer(page, channel)).toHaveValue('still typing');
  // Said while the browser was away: filled in from the history.
  await context.setOffline(true);
  await server.start();
  const bob = await IrcUser.connect(server.ircPort, unique('bob'), channel);
  await bob.say(channel, 'said meanwhile');
  await expect(page.locator('.offline-note')).toBeVisible();
  await context.setOffline(false);
  await expect(line(page, 'said meanwhile')).toHaveCount(1, { timeout: 30_000 });
  await expect(line(page, 'before the restart')).toHaveCount(1);
  await expect(composer(page, channel)).toHaveValue('still typing');
  await composer(page, channel).press('Enter');
  await bob.expect(/PRIVMSG \S+ :still typing$/);
  await expect(line(page, 'still typing')).toHaveCount(1);
  bob.close();
});

test('two tabs of one account show the same conversation', async ({ page, server, context }) => {
  const account = unique('ann');
  const channel = `#${unique('sync')}`;
  await register(page, server, account, 'correct horse battery staple', true);
  await open(page, channel);
  await say(page, channel, 'from the first tab');
  await expect(line(page, 'from the first tab')).toBeVisible();

  const second = await context.newPage();
  await second.goto(server.url);
  await second.locator('.shell').waitFor();
  await open(second, channel);
  await expect(line(second, 'from the first tab')).toBeVisible();
  await say(second, channel, 'from the second tab');
  await expect(line(page, 'from the second tab')).toHaveCount(1);
});

test('the reading position survives a visit to another conversation', async ({ page, server, irc }) => {
  const channel = `#${unique('pos')}`;
  const bob = await irc(unique('bob'), channel);
  bob.send(...Array.from({ length: 90 }, (_, i) => `PRIVMSG ${channel} :row ${i} of the list`));
  await bob.expect(/:row 89 of the list$/);
  await connect(page, server, unique('ann'));
  await open(page, channel);
  await expect(line(page, 'row 89 of the list')).toBeVisible();
  const view = page.locator('.scroller');
  await line(page, 'row 60 of the list').first().scrollIntoViewIfNeeded();
  await view.evaluate((el) => el.dispatchEvent(new Event('scroll')));
  await page.waitForTimeout(200);
  const before = await line(page, 'row 60 of the list').first().boundingBox();
  await open(page, `#${unique('other')}`);
  await open(page, channel);
  await page.waitForTimeout(200);
  const after = await line(page, 'row 60 of the list').first().boundingBox();
  expect(Math.abs(before!.y - after!.y)).toBeLessThan(8);
  // New messages do not pull the reader away.
  await bob.say(channel, 'something new');
  await expect(page.locator('.jump-latest')).toBeVisible();
  await page.locator('.jump-latest').click();
  await expect(line(page, 'something new')).toBeInViewport();
});
