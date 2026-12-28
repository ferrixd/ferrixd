import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import type { Page } from '@playwright/test';

import { composer, connect, expect, line, open, say, test, unique } from './fixtures.ts';
import { Ferrixd } from './server.ts';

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

test('says that writing needs an account', async ({ page, server, irc }) => {
  const channel = `#${unique('reg')}`;
  const bob = await irc(unique('bob'), channel);
  bob.send(`MODE ${channel} +M`);
  await bob.expect(/ MODE \S+ \+M/);
  const nick = unique('ann');
  await connect(page, server, nick);
  await open(page, channel);
  await bob.say(channel, 'You can read this');
  await expect(line(page, 'You can read this')).toBeVisible();
  await say(page, channel, 'May I?');
  const refused = page.locator('.line.outgoing.failed');
  await expect(refused).toContainText(`Only people with an account can write in ${channel}.`);
  // It says so itself: no message covers it, not for the typing notice either.
  await expect(page.locator('.toast')).toHaveCount(0);
  // With voice, the same message arrives.
  bob.send(`MODE ${channel} +v ${nick}`);
  await bob.expect(/ MODE \S+ \+v/);
  await refused.getByRole('button', { name: 'Try again' }).click();
  await bob.expect(/PRIVMSG \S+ :May I\?$/);
  await expect(refused).toHaveCount(0);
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

test('the switcher is gone as soon as something is chosen', async ({ page, server }) => {
  await connect(page, server, unique('ann'));
  await page.keyboard.press('Control+k');
  const input = page.locator('.switcher-input');
  await input.fill(`#${unique('sw')}`);
  // Looked at in the same step: who presses Ctrl+K again at once has one, not two.
  const left = await input.evaluate((el) => {
    el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
    return document.querySelectorAll('dialog.switcher').length;
  });
  expect(left).toBe(0);
});

test("a bot's command is completed, checked and answered", async ({ page, server, irc }) => {
  const channel = `#${unique('cmds')}`;
  const bot = await irc(unique('robo'), channel);
  bot.send('CAP REQ :draft/bot-cmds');
  await bot.expect(/ACK :?draft\/bot-cmds/);
  await connect(page, server, unique('ann'));
  await open(page, channel);
  const input = composer(page, channel);
  await input.pressSequentially('/wea');
  const asked = await bot.expect(/\+draft\/bot-cmds-query.* TAGMSG /);
  const ann = /:([^!\s]+)!/.exec(asked)![1]!;
  const commands = [{ name: 'weather', description: 'Look it up', contexts: ['public'], options: [{ name: 'city', type: 'string', required: true }, { name: 'days', type: 'int' }] }];
  bot.send(`@+draft/bot-cmds=${Buffer.from(JSON.stringify({ commands })).toString('base64')} TAGMSG ${ann}`);
  const offer = page.getByRole('option', { name: /\/weather city \[days\]/ });
  await expect(offer).toContainText('not marked as a bot');
  await input.press('Tab');
  await expect(input).toHaveValue('/weather ');

  // What does not fit is not sent, and stays to be corrected.
  await input.fill('/weather Berlin soon');
  await input.press('Enter');
  await expect(page.getByText('days is a whole number.')).toBeVisible();
  await expect(input).toHaveValue('/weather Berlin soon');
  await input.fill('/weather Berlin 3');
  await input.press('Enter');
  const call = await bot.expect(/\+draft\/bot-cmd=/);
  const id = /msgid=([^; ]+)/.exec(call)![1]!;
  expect(JSON.parse(Buffer.from(/\+draft\/bot-cmd=([^; ]+)/.exec(call)![1]!, 'base64').toString())).toEqual({ name: 'weather', options: { city: 'Berlin', days: 3 }, bot: bot.nick });
  await expect(line(page, '/weather city:Berlin days:3')).toBeVisible();
  bot.send(`@+reply=${id} PRIVMSG ${channel} :Sunny`);
  await expect(line(page, 'Sunny').locator('.quote')).toContainText('/weather city:Berlin days:3');
});

test('shows the steps of a bot and lets the one who asked decide', async ({ page, server, irc }) => {
  const channel = `#${unique('steps')}`;
  const bot = await irc(unique('robo'), channel);
  bot.send('CAP REQ :draft/bot-tools');
  await bot.expect(/ACK :?draft\/bot-tools/);
  await connect(page, server, unique('ann'));
  await open(page, channel);
  await composer(page, channel).fill('restart it, please');
  await composer(page, channel).press('Enter');
  const id = /msgid=([^; ]+)/.exec(await bot.expect(/restart it, please/))![1]!;
  const says = (value: unknown) => bot.send(`@+draft/bot-tools=${Buffer.from(JSON.stringify(value)).toString('base64')} TAGMSG ${channel}`);
  says({ msg: 'workflow', id: 'w', state: 'start', name: 'Restart', trigger: id, features: ['interactive'] });
  says({ msg: 'step', wid: 'w', sid: 's', type: 'tool-call', state: 'pending-approval', tool: 'shell', content: { cmd: 'restart nginx' } });
  const work = line(page, 'restart it, please').locator('details');
  await expect(work).toContainText('restart nginx');
  await expect(work.locator('summary')).toContainText('waits for a decision');
  await work.getByRole('button', { name: 'Refuse' }).click();
  const signal = await bot.expect(/\+draft\/bot-tools=.* TAGMSG robo/);
  expect(JSON.parse(Buffer.from(/\+draft\/bot-tools=([^; ]+)/.exec(signal)![1]!, 'base64').toString())).toEqual({ msg: 'action', action: 'reject', target: 's' });
  says({ msg: 'workflow', id: 'w', state: 'cancelled', 'cancelled-by': 'ann' });
  await expect(work.locator('summary')).toContainText('stopped by ann');
  await expect(work.getByRole('button')).toHaveCount(0);
});

/** `(module (memory (export "memory") 1) (func (export "alloc") (param i32) (result i32) i32.const 0))` */
const SMALL_PLUGIN = 'AGFzbQEAAAABBgFgAX8BfwMCAQAFAwEAAQcSAgZtZW1vcnkCAAVhbGxvYwAACgYBBABBAAs=';

test('operators bring in a bot that a member asked for', async ({ browser }, info) => {
  const plugins = mkdtempSync(join(tmpdir(), 'ferrixd-plugins-'));
  writeFileSync(join(plugins, 'dice.wasm'), Buffer.from(SMALL_PLUGIN, 'base64'));
  const bots = `[plugins.bots.dice]\nnick = "dice"\nrealname = "Rolls dice"\noffered_in = ["#games*"]`;
  const server = new Ferrixd(24305 + info.parallelIndex * 10, `[plugins]\ndir = "${plugins}"\n\n[plugins.grants]\ndice = ["bot"]\n\n${bots}\n`);
  await server.start();
  const contexts = [await browser.newContext(), await browser.newContext()];
  try {
    const [ann, bob] = (await Promise.all(contexts.map((c) => c.newPage()))) as [Page, Page];
    await connect(ann, server, 'ann');
    await open(ann, '#games');
    await connect(bob, server, 'bob');
    await open(bob, '#games');

    await composer(bob, '#games').fill('/bots');
    await composer(bob, '#games').press('Enter');
    const asking = bob.getByRole('dialog');
    await expect(asking.getByRole('listitem')).toContainText('Rolls dice');
    await asking.getByLabel('Why would you like a bot here?').fill('for tonight');
    await asking.getByRole('button', { name: 'Ask for it: dice' }).click();
    await expect(asking.getByRole('listitem')).toContainText('somebody asked for it');

    await expect(ann.getByText('bob would like the bot dice here: “for tonight”.')).toBeVisible();
    await ann.getByRole('button', { name: 'Channel settings' }).click();
    const settings = ann.getByRole('dialog');
    await expect(settings.getByRole('listitem').filter({ hasText: 'dice' })).toContainText('bob asked for it · for tonight');
    await settings.getByRole('button', { name: 'Add: dice' }).click();
    await expect(settings.getByRole('button', { name: 'Remove: dice' })).toBeVisible();
    await expect(asking.getByRole('listitem')).toContainText('in the channel');
  } finally {
    await Promise.all(contexts.map((c) => c.close()));
    await server.destroy();
    rmSync(plugins, { recursive: true, force: true });
  }
});
