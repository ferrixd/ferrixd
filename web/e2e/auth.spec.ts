import { existsSync, readFileSync, writeFileSync } from 'node:fs';

import { connect, expect, open, register, say, test, unique } from './fixtures.ts';
import { Ferrixd } from './server.ts';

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

test('where an account is required, registers it before connecting', async ({ page, server }) => {
  const closed = new Ferrixd(server.port + 5, '', 'required = true');
  await closed.start();
  try {
    const account = unique('cat');
    await page.goto(closed.url);
    await expect(page.getByText('This server can only be used with an account.')).toBeVisible();
    await expect(page.getByRole('tab', { name: 'Connect without an account' })).toHaveCount(0);
    await register(page, closed, account, PASSWORD);
    await expect(page.locator('.sidebar')).toContainText(account);
    await page.getByRole('button', { name: 'Settings' }).click();
    await page.getByRole('button', { name: 'Log out' }).click();
    // The name is taken now: said on the form, which keeps it.
    await page.getByRole('tab', { name: 'Create an account' }).click();
    await page.locator('#login-account').fill(account);
    await page.locator('#login-password').fill(PASSWORD);
    await page.locator('#login-panel button[type=submit]').click();
    await expect(page.getByRole('alert')).toContainText('exists');
    await expect(page.locator('#login-account')).toHaveValue(account);
  } finally {
    await closed.destroy();
  }
});

for (const [what, required] of [['before connecting', true], ['while connected', false]] as const) {
  test(`says that the code of a new account could not be sent, ${what}`, async ({ page, server }, info) => {
    // The mail is on its way until this file is there, then it fails.
    const fail = info.outputPath('fail');
    const failing = new Ferrixd(server.port + 5, '', `required = ${required}\nverification = "command"\ncommand = ["/bin/sh", "-c", "while [ ! -e '${fail}' ]; do sleep 0.1; done; exit 1"]`);
    await failing.start();
    try {
      const account = unique('dot');
      await page.goto(failing.url);
      const undelivered = page.getByRole('heading', { name: 'The code could not be sent' });
      const fill = async () => {
        await page.locator('#login-account').fill(account);
        await page.locator('#login-password').fill(PASSWORD);
        await page.locator('#login-email').fill('dot@example.org');
        await page.locator('#login-panel button[type=submit]').click();
      };
      await page.getByRole('tab', { name: 'Create an account' }).click();
      await fill();
      await expect(page.getByRole('heading', { name: 'Check your e-mail' })).toBeVisible();
      writeFileSync(fail, '');
      await expect(undelivered).toBeVisible();
      await expect(page.getByRole('alert').first()).toContainText(`${account} was not created`);
      await page.getByRole('button', { name: 'Back', exact: true }).click();
      if (required) {
        // To the form, for the next try: the name is free again. (This one
        // fails at once.)
        await expect(page.locator('#login-account')).toHaveValue(account);
        await fill();
        await expect(undelivered).toBeVisible();
      } else {
        await expect(page.locator('.shell')).toBeVisible();
        await expect(page.locator('.verify-resume')).toBeHidden();
      }
    } finally {
      await failing.destroy();
    }
  });
}

test('says that the code could not be sent also if both answers come at once', async ({ page, server }) => {
  const closed = new Ferrixd(server.port + 5, '', 'required = true');
  await closed.start();
  try {
    // Before the screen for the code is there: the server is not that fast.
    await page.routeWebSocket(/\/irc$/, (socket) => {
      socket.onMessage((line) => {
        const account = /^REGISTER (\S+)/.exec(String(line))?.[1];
        if (account) socket.send(`:srv REGISTER VERIFICATION_REQUIRED ${account} :Sent\r\n:srv FAIL VERIFY DELIVERY_FAILED ${account} :Could not send`);
      });
    });
    await page.goto(closed.url);
    await page.getByRole('tab', { name: 'Create an account' }).click();
    await page.locator('#login-account').fill('gus');
    await page.locator('#login-password').fill(PASSWORD);
    await page.locator('#login-email').fill('gus@example.org');
    await page.locator('#login-panel button[type=submit]').click();
    await expect(page.getByRole('heading', { name: 'The code could not be sent' })).toBeVisible();
    await expect(page.locator('#verify-code')).toBeHidden();
    await page.getByRole('button', { name: 'Back', exact: true }).click();
    await expect(page.locator('#login-email')).toBeVisible();
    await expect(page.locator('#login-account')).toHaveValue('gus');
  } finally {
    await closed.destroy();
  }
});

test('takes a code that was sent before codes were turned off', async ({ page, server }, info) => {
  const mail = info.outputPath('mail');
  const changed = new Ferrixd(server.port + 5, '', `required = true\nverification = "command"\ncommand = ["/bin/sh", "-c", "echo $FERRIXD_CODE > '${mail}'"]`);
  await changed.start();
  try {
    const account = unique('hal');
    await page.goto(changed.url);
    await page.getByRole('tab', { name: 'Create an account' }).click();
    await page.locator('#login-account').fill(account);
    await page.locator('#login-password').fill(PASSWORD);
    await page.locator('#login-email').fill('hal@example.org');
    await page.locator('#login-panel button[type=submit]').click();
    await expect(page.locator('#verify-code')).toBeVisible();
    await expect.poll(() => existsSync(mail) && readFileSync(mail, 'utf8').trim()).toBeTruthy();
    changed.reload('required = true\nmin_password_length = 9');
    const config = async () => (await (await page.request.get(`${changed.url}config.json`)).json()) as object;
    // (Another change of the same reload tells when it is there.)
    await expect.poll(config).toMatchObject({ min_password_length: 9 });
    expect(await config()).toMatchObject({ email_verification: true });
    await page.reload();
    await page.locator('#login-account').fill(account);
    await page.getByRole('button', { name: 'Enter the code from the e-mail' }).click();
    await page.locator('#verify-code').fill(readFileSync(mail, 'utf8').trim());
    await page.getByRole('button', { name: 'Verify', exact: true }).click();
    await page.locator('#login-nick').fill(account);
    await page.locator('#login-password').fill(PASSWORD);
    await page.locator('#login-panel button[type=submit]').click();
    await expect(page.locator('.sidebar')).toContainText(account);
    // Nobody is waited for any more.
    expect(await config()).toMatchObject({ email_verification: false });
  } finally {
    await changed.destroy();
  }
});

test('does not log in after all once the code is left for later', async ({ page, server }, info) => {
  const mail = info.outputPath('mail');
  const closed = new Ferrixd(server.port + 5, '', `required = true\nverification = "command"\ncommand = ["/bin/sh", "-c", "echo $FERRIXD_CODE > '${mail}'"]`);
  await closed.start();
  try {
    const account = unique('ivo');
    let answer = () => {};
    const answered = new Promise<void>((resolve) => (answer = resolve));
    let logins = 0;
    // The answer to the code takes its time.
    await page.routeWebSocket(/\/irc$/, (socket) => {
      const upstream = socket.connectToServer();
      socket.onMessage((line) => {
        if (String(line).startsWith('AUTHENTICATE')) logins++;
        upstream.send(line);
      });
      upstream.onMessage(async (line) => {
        if (String(line).includes('VERIFY SUCCESS')) await answered;
        socket.send(line);
      });
    });
    await page.goto(closed.url);
    await page.getByRole('tab', { name: 'Create an account' }).click();
    await page.locator('#login-account').fill(account);
    await page.locator('#login-password').fill(PASSWORD);
    await page.locator('#login-email').fill('ivo@example.org');
    await page.locator('#login-panel button[type=submit]').click();
    await expect.poll(() => existsSync(mail) && readFileSync(mail, 'utf8').trim()).toBeTruthy();
    await page.locator('#verify-code').fill(readFileSync(mail, 'utf8').trim());
    await page.getByRole('button', { name: 'Verify', exact: true }).click();
    await page.getByRole('button', { name: 'Verify later' }).click();
    await page.locator('#login-password').fill('typing');
    answer();
    await page.waitForTimeout(1500);
    expect(logins).toBe(0);
    await expect(page.locator('#login-password')).toHaveValue('typing');
    // The code counted all the same.
    await page.locator('#login-nick').fill(account);
    await page.locator('#login-password').fill(PASSWORD);
    await page.locator('#login-panel button[type=submit]').click();
    await expect(page.locator('.sidebar')).toContainText(account);
  } finally {
    await closed.destroy();
  }
});

test('takes a code left for later also if codes are new to the server', async ({ page, server }, info) => {
  const mail = info.outputPath('mail');
  const changed = new Ferrixd(server.port + 5, '', 'required = true');
  await changed.start();
  try {
    const account = unique('fay');
    await page.goto(changed.url);
    const enter = page.getByRole('button', { name: 'Enter the code from the e-mail' });
    await expect(page.locator('#login-password')).toBeVisible();
    await expect(enter).toBeHidden();
    changed.reload(`required = true\nverification = "command"\ncommand = ["/bin/sh", "-c", "echo $FERRIXD_CODE > '${mail}'"]`);
    await expect.poll(async () => (await (await page.request.get(`${changed.url}config.json`)).json()) as object).toMatchObject({ email_verification: true });
    // The page still knows what it was told when it was loaded.
    await page.getByRole('tab', { name: 'Create an account' }).click();
    await page.locator('#login-account').fill(account);
    await page.locator('#login-password').fill(PASSWORD);
    await page.locator('#login-email').fill('fay@example.org');
    await page.locator('#login-panel button[type=submit]').click();
    await page.getByRole('button', { name: 'Verify later' }).click();
    await expect.poll(() => existsSync(mail) && readFileSync(mail, 'utf8').trim()).toBeTruthy();
    await enter.click();
    await page.locator('#verify-code').fill(readFileSync(mail, 'utf8').trim());
    await page.getByRole('button', { name: 'Verify', exact: true }).click();
    await page.locator('#login-nick').fill(account);
    await page.locator('#login-password').fill(PASSWORD);
    await page.locator('#login-panel button[type=submit]').click();
    await expect(page.locator('.sidebar')).toContainText(account);
  } finally {
    await changed.destroy();
  }
});

test('takes a code that was left for later from the login screen', async ({ page, server }, info) => {
  const mail = info.outputPath('mail');
  const closed = new Ferrixd(server.port + 5, '', `required = true\nverification = "command"\ncommand = ["/bin/sh", "-c", "echo $FERRIXD_CODE > '${mail}'"]`);
  await closed.start();
  try {
    const account = unique('eli');
    await page.goto(closed.url);
    await page.getByRole('tab', { name: 'Create an account' }).click();
    await page.locator('#login-account').fill(account);
    await page.locator('#login-password').fill(PASSWORD);
    await page.locator('#login-email').fill('eli@example.org');
    await page.locator('#login-panel button[type=submit]').click();
    await page.getByRole('button', { name: 'Verify later' }).click();
    await expect.poll(() => existsSync(mail) && readFileSync(mail, 'utf8').trim()).toBeTruthy();
    // Also after a reload, when nothing is known of it any more.
    await page.reload();
    await page.locator('#login-nick').fill(account);
    await page.locator('#login-account').fill(account);
    await page.getByRole('button', { name: 'Enter the code from the e-mail' }).click();
    await page.locator('#verify-code').fill(readFileSync(mail, 'utf8').trim());
    await page.getByRole('button', { name: 'Verify', exact: true }).click();
    await page.locator('#login-password').fill(PASSWORD);
    await page.locator('#login-panel button[type=submit]').click();
    await expect(page.locator('.sidebar')).toContainText(account);
  } finally {
    await closed.destroy();
  }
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
