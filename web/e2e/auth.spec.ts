import { connect, expect, open, register, say, test, unique } from './fixtures.ts';

const PASSWORD = 'correct horse battery staple';

test('registers an account, logs out and in again', async ({ page, server }) => {
  const account = unique('ann');
  await register(page, server, account, PASSWORD);
  await expect(page.locator('.sidebar')).toContainText(account);

  await page.getByRole('button', { name: 'Settings' }).click();
  await page.getByRole('button', { name: 'Log out' }).click();
  await expect(page.locator('#login-panel')).toBeVisible();

  await page.getByRole('tab', { name: 'Log in with an account' }).click();
  await page.locator('#login-account').fill(account);
  await page.locator('#login-password').fill('not the password');
  await page.locator('#login-panel button[type=submit]').click();
  await expect(page.getByRole('alert')).not.toBeEmpty();
  await expect(page.locator('.shell')).toHaveCount(0);

  await page.locator('#login-password').fill(PASSWORD);
  await page.locator('#login-panel button[type=submit]').click();
  await expect(page.locator('.shell')).toBeVisible();
});

test('a remembered login survives a reload', async ({ page, server }) => {
  const account = unique('bea');
  await register(page, server, account, PASSWORD, true);
  await open(page, `#${account}`);
  await say(page, `#${account}`, 'before the reload');
  await expect(page.locator('.line .body')).toContainText('before the reload');
  // The password itself is never stored.
  await expect.poll(() => page.evaluate(() => localStorage.getItem('ferrix.login'))).toContain('token');
  expect(await page.evaluate(() => JSON.stringify(localStorage))).not.toContain(PASSWORD);

  await page.reload();
  await expect(page.locator('.shell')).toBeVisible();
  await expect(page.getByRole('button', { name: new RegExp(`#${account}`) }).first()).toBeVisible();
});

test('registering with "Remember me" is done only once the login is saved', async ({ page, server, context }) => {
  const account = unique('cat');
  // The server's answer to `REGISTER`, and what follows it, waits for `answer`.
  const waiting: (() => void)[] = [];
  let holding = true;
  await page.routeWebSocket(/./, (ws) => {
    const upstream = ws.connectToServer();
    ws.onMessage((message) => upstream.send(message));
    upstream.onMessage((message) => {
      if (holding && (waiting.length || String(message).includes('REGISTER SUCCESS'))) waiting.push(() => ws.send(message));
      else ws.send(message);
    });
  });
  const answer = () => {
    holding = false;
    for (const send of waiting.splice(0)) send();
  };

  // Without the answer there is no login to save: `register` gives up on it,
  // although the app is there.
  await expect(register(page, server, account, PASSWORD, true)).rejects.toThrow('fxlt1.');
  await expect(page.locator('.shell')).toBeVisible();
  expect(waiting.length).toBeGreaterThan(0);

  answer();
  await expect.poll(() => page.evaluate(() => localStorage.getItem('ferrix.login'))).toContain('fxlt1.');
  const second = await context.newPage();
  await second.goto(server.url);
  await expect(second.locator('.shell')).toBeVisible();
  await expect(second.locator('.sidebar')).toContainText(account);
});

test('explains a nickname the server would refuse', async ({ page, server }) => {
  await page.goto(server.url);
  await page.locator('#login-nick').fill('1 bad nick');
  await expect(page.locator('#login-nick-hint')).toBeVisible();
  await expect(page.locator('#login-nick')).toHaveAttribute('aria-invalid', 'true');
});

test('leads a newcomer to a channel', async ({ page, server }) => {
  const nick = unique('new');
  await connect(page, server, nick);
  await page.getByRole('button', { name: /^Join a channel.+/ }).click();
  await page.locator('.switcher-input').fill(`#${nick}`);
  await page.keyboard.press('Enter');
  await expect(page.getByRole('heading', { name: `#${nick}` }).first()).toBeVisible();
  await expect(page.getByRole('heading', { name: /^Welcome to/ })).toBeHidden();
});

test('nothing keeps moving while nothing happens', async ({ page, server }) => {
  // Endless decoration costs battery (the login screen once kept WebKit at
  // three full cores) and has no way to be paused (WCAG 2.2.2).
  const endless = () => page.evaluate(() => document.getAnimations().filter((a) => a.effect?.getTiming().iterations === Infinity).map((a) => (a as CSSAnimation).animationName));
  await page.goto(server.url);
  await expect(page.locator('#login-nick')).toBeVisible();
  expect(await endless()).toEqual([]);
  await connect(page, server, unique('ann'));
  // (The dot for "connecting" may still be on its last beat.)
  await expect.poll(endless).toEqual([]);
});
