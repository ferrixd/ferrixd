import { composer, connect, expect, line, open, register, say, test, unique } from './fixtures.ts';

const PASSWORD = 'correct horse battery staple';

test('scrolls through 3000 messages to the first and back', async ({ page, server, irc }) => {
  test.setTimeout(90_000);
  const channel = `#${unique('long')}`;
  const bob = await irc(unique('bob'), channel);
  for (let from = 0; from < 3000; from += 500) {
    bob.send(...Array.from({ length: 500 }, (_, i) => `PRIVMSG ${channel} :straw ${from + i}.`));
    await bob.expect(new RegExp(`PRIVMSG \\S+ :straw ${from + 499}\\.$`));
  }
  let requests = 0;
  page.on('websocket', (socket) => socket.on('framesent', ({ payload }) => {
    if (String(payload).includes('CHATHISTORY')) requests += 1;
  }));
  await connect(page, server, unique('ann'));
  await open(page, channel);
  await expect(line(page, 'straw 2999.')).toBeVisible();

  // In the page itself: 60 pages with several calls from here for each take
  // longer than all of the scrolling, in Firefox more than a minute.
  await page.locator('.scroller').evaluate(async (view) => {
    const first = () => [...view.querySelectorAll('.line')].some((el) => el.textContent?.includes('straw 0.'));
    for (const end = Date.now() + 60_000; !first() && Date.now() < end;) {
      view.scrollBy(0, -100_000);
      await new Promise(requestAnimationFrame);
    }
  });
  await expect(line(page, 'straw 0.')).toHaveCount(1);
  await expect(line(page, 'straw 2999.')).toHaveCount(0);

  // Nothing is loaded over and over while nobody scrolls.
  await page.waitForTimeout(1000);
  const before = requests;
  await page.waitForTimeout(2000);
  expect(requests).toBe(before);

  await page.getByRole('button', { name: /Latest messages|new message/i }).click();
  await expect(line(page, 'straw 2999.')).toBeInViewport();
  await bob.say(channel, 'one more');
  await expect(line(page, 'one more')).toBeInViewport();
});

test('an operator moderates: kick, ban, delete, settings', async ({ page, server, irc }) => {
  const channel = `#${unique('mod')}`;
  await connect(page, server, unique('ann'));
  await open(page, channel);
  const bob = await irc(unique('bob'), channel);
  await bob.say(channel, 'nonsense');
  page.on('dialog', (dialog) => void dialog.accept());

  await line(page, 'nonsense').hover();
  await line(page, 'nonsense').getByRole('button', { name: 'Delete' }).click();
  await expect(line(page, 'nonsense')).toHaveCount(0);

  await page.locator('.members').getByRole('button', { name: bob.nick }).click();
  await page.locator('.moderation').getByRole('button', { name: 'Ban' }).click();
  const asked = page.getByRole('dialog', { name: 'Ban' });
  await asked.getByLabel('For how long').selectOption('1 hour');
  await asked.getByRole('button', { name: 'Ban' }).click();
  await bob.expect(new RegExp(` KICK ${channel} ${bob.nick}`));
  bob.send(`JOIN ${channel}`);
  await bob.expect(/ 474 /);

  await page.getByRole('button', { name: 'Channel settings' }).click();
  const sheet = page.getByRole('dialog', { name: `Settings of ${channel}` });
  await expect(sheet.locator('.ban-list li')).toContainText(/Banned · by \S+ · .* · until /);
  await expect(sheet.locator('.ban-list li')).not.toContainText('~t:');
  await sheet.getByRole('button', { name: /^Remove the entry for/ }).click();
  await expect(sheet.locator('.ban-list li')).toHaveCount(0);
  await sheet.getByLabel('Topic', { exact: true }).fill('All welcome');
  await sheet.getByLabel('Key', { exact: true }).fill('sesame');
  await sheet.getByRole('button', { name: 'Save' }).click();
  await expect(page.locator('.topbar .topic')).toHaveText('All welcome');
  bob.send(`JOIN ${channel} sesame`);
  await bob.expect(new RegExp(` 366 \\S+ ${channel} [\\s\\S]*`));

  // The key is known here, too: after a reload one is back in the channel. It
  // goes out after the topic, and is only known once the server has answered.
  await expect(line(page, 'sesame')).toBeVisible();
  await page.reload();
  await page.locator('#login-nick').fill(unique('ann'));
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await page.locator('.sidebar').getByRole('button', { name: channel }).click();
  await say(page, channel, 'back again');
  await bob.expect(/PRIVMSG \S+ :back again$/);
});

test('finds channels and asks for a key', async ({ page, server, irc }) => {
  const [open1, locked] = [`#${unique('open')}`, `#${unique('locked')}`];
  const bob = await irc(unique('bob'), open1, locked);
  bob.send(`TOPIC ${open1} :Everything about ${open1.slice(1)}`, `MODE ${locked} +k sesame`);
  await bob.expect(/ MODE \S+ \+k/);
  await connect(page, server, unique('ann'));
  await page.getByRole('button', { name: 'Browse channels' }).click();
  const list = page.getByRole('dialog', { name: 'Channels of this network' });
  await list.getByRole('searchbox').fill(`about ${open1.slice(1)}`);
  await list.getByRole('button', { name: open1 }).click();
  await expect(composer(page, open1)).toBeFocused();

  await say(page, open1, '/list locked');
  await list.getByRole('searchbox').fill(locked);
  await list.getByRole('button', { name: locked }).click();
  const question = page.getByRole('dialog', { name: `Key for ${locked}` });
  await question.getByLabel('Key').fill('sesame');
  await question.getByRole('button', { name: 'Join', exact: true }).click();
  await expect(composer(page, locked)).toBeVisible();
});

test('the settings list the connected devices', async ({ page, server, browser }) => {
  const account = unique('ann');
  await register(page, server, account, PASSWORD, true);
  const context = await browser.newContext();
  const other = await context.newPage();
  await other.goto(server.url);
  await other.getByRole('tab', { name: 'Log in with an account' }).click();
  await other.locator('#login-nick').fill(account);
  await other.locator('#login-account').fill(account);
  await other.locator('#login-password').fill(PASSWORD);
  await other.locator('#login-panel button[type=submit]').click();
  await expect(other.locator('.shell .state')).toHaveText('Connected');
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByRole('tab', { name: 'Security' }).click();
  await page.locator('#account-devices summary').click();
  const devices = page.getByRole('list', { name: 'Connected now' }).getByRole('listitem');
  await expect(devices).toHaveCount(2);
  await expect(devices.first()).toContainText('This device');
  await expect(devices.last()).toContainText('Last active');
  await expect(devices.last()).toContainText('127.0.0.1');
  await context.close();
});

test('says so when the current password is wrong', async ({ page, server }) => {
  const account = unique('ann');
  await register(page, server, account, PASSWORD, true);
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByRole('tab', { name: 'Security' }).click();
  await page.locator('#account-password summary').click();
  await page.getByLabel('Current password').first().fill('a-wrong-one');
  await page.locator('#account-new').fill('a-new-password');
  await page.locator('#account-new-again').fill('a-new-password');
  await page.locator('#account-password').getByRole('button', { name: 'Change password' }).click();
  await expect(page.locator('#account-password')).toContainText('The current password is wrong.');
});

test('a password change renews the login of this browser', async ({ page, server }) => {
  const account = unique('ann');
  await register(page, server, account, 'first-password', true);
  await expect.poll(() => page.evaluate(() => localStorage.getItem('ferrix.login'))).toContain('token');
  const before = await page.evaluate(() => localStorage.getItem('ferrix.login'));
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByRole('tab', { name: 'Security' }).click();
  await page.locator('#account-password summary').click();
  await page.locator('#account-old').fill('first-password');
  await page.locator('#account-new').fill('second-password');
  await page.locator('#account-new-again').fill('second-password');
  await page.locator('#account-password').getByRole('button', { name: 'Change password' }).click();
  await expect(page.locator('#account-password')).toContainText('Password changed.');
  await expect.poll(() => page.evaluate(() => localStorage.getItem('ferrix.login'))).not.toBe(before);
  await expect.poll(() => page.evaluate(() => localStorage.getItem('ferrix.login'))).toContain('token');
  await page.reload();
  await expect(page.locator('.shell .state')).toHaveText('Connected');
  await expect(page.locator('.me-card')).toContainText(account);

  // And the account can be deleted with the new one.
  page.on('dialog', (dialog) => void dialog.accept());
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByRole('tab', { name: 'Security' }).click();
  await page.locator('#account-delete summary').click();
  await page.locator('#account-drop').fill('second-password');
  await page.locator('#account-delete').getByRole('button', { name: 'Delete account' }).click();
  await expect(page.locator('.login-screen')).toBeVisible();
  await expect(page.locator('#login-nick, #login-account').first()).toBeVisible();
});

test('the security settings do not move when the server has answered', async ({ page, server }) => {
  await register(page, server, unique('ann'), PASSWORD, true);
  await expect.poll(() => page.evaluate(() => localStorage.getItem('ferrix.login'))).toContain('token');
  // A slow server: what it says after the question waits for `answer`.
  let asked = false;
  const waiting: (() => void)[] = [];
  await page.routeWebSocket(/./, (ws) => {
    const upstream = ws.connectToServer();
    ws.onMessage((message) => {
      asked ||= String(message).includes('WHOIS');
      upstream.send(message);
    });
    upstream.onMessage((message) => {
      if (asked) waiting.push(() => ws.send(message));
      else ws.send(message);
    });
  });
  const answer = () => {
    asked = false;
    for (const send of waiting.splice(0)) send();
  };
  await page.reload();
  await expect(page.locator('.shell .state')).toHaveText('Connected');
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByRole('tab', { name: 'Security' }).click();
  await expect(page.locator('.security-status .spinner')).toBeVisible();
  await expect.poll(() => waiting.length).toBeGreaterThan(0);
  const place = () => page.locator('#account-delete summary').evaluate((x) => x.getBoundingClientRect().top);
  const before = await place();
  answer();
  await expect(page.locator('.security-status .spinner')).toHaveCount(0);
  await expect(page.locator('.security-status')).toContainText('Not encrypted');
  expect(await place()).toBe(before);
});

test('direct conversations are back after a reload', async ({ page, server, irc }) => {
  const account = unique('ann');
  const bob = await irc(unique('bob'));
  await register(page, server, account, PASSWORD, true);
  await expect.poll(() => page.evaluate(() => localStorage.getItem('ferrix.login'))).toContain('token');
  await open(page, bob.nick);
  await say(page, bob.nick, 'hello bob');
  await bob.expect(/ :hello bob$/);
  await page.reload();
  await expect(page.locator('.shell .state')).toHaveText('Connected');
  await page.locator('.sidebar').getByRole('button', { name: bob.nick }).click();
  await expect(line(page, 'hello bob')).toBeVisible();
});

test('a member list of thousands scrolls', async ({ page, server, irc }) => {
  const channel = `#${unique('crowd')}`;
  await connect(page, server, unique('ann'));
  await open(page, channel);
  const users = await Promise.all(Array.from({ length: 60 }, (_, i) => irc(unique(`user${String(i).padStart(2, '0')}x`), channel)));
  const list = page.locator('.members');
  await expect(list.locator('h2')).toHaveText('Members (61)');
  await expect(list.getByRole('button', { name: users.at(-1)!.nick })).toHaveCount(0);
  await list.locator('.members-scroll').evaluate((el) => (el.scrollTop = el.scrollHeight));
  await expect(list.getByRole('button', { name: users.at(-1)!.nick })).toBeInViewport();
  await list.getByRole('searchbox').fill('user07');
  await expect(list.locator('.member')).toHaveCount(1);
});
