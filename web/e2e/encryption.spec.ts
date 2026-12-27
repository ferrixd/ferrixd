/** End-to-end encrypted messages between real browsers and a real server. */

import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join } from 'node:path';

import type { Browser, Page } from '@playwright/test';

import { composer, expect, keysPublished, line, open, register, say, test as base, unique } from './fixtures.ts';
import { Ferrixd } from './server.ts';

const test = base.extend<object, { server: Ferrixd }>({
  server: [
    // eslint-disable-next-line no-empty-pattern
    async ({}, use, info) => {
      const server = new Ferrixd(25300 + info.parallelIndex * 10, '\n[e2ee]\nenabled = true\n');
      await server.start();
      await use(server);
      await server.destroy();
    },
    { scope: 'worker' },
  ],
});

// Several browsers, one after the other, each with a new account: WebKit takes
// nearly 40 seconds for some of these when all goes well.
test.describe.configure({ timeout: 90_000 });

const PASSWORD = 'correct horse battery';

/** A browser of its own, logged in to a new account. */
async function person(browser: Browser, server: Ferrixd, account: string): Promise<Page> {
  const page = await (await browser.newContext()).newPage();
  await register(page, server, account, PASSWORD);
  // (The server takes its time to hash the password.)
  await expect(page.getByText('Account registered and logged in')).toBeVisible();
  await keysPublished(server, account);
  return page;
}

/** Another browser of the same person. */
async function another(browser: Browser, server: Ferrixd, account: string): Promise<Page> {
  const page = await (await browser.newContext()).newPage();
  await login(page, server, account);
  return page;
}

async function login(page: Page, server: Ferrixd, account: string): Promise<void> {
  await page.goto(server.url);
  await page.getByRole('tab', { name: 'Log in with an account' }).click();
  await page.locator('#login-nick').fill(account);
  await page.locator('#login-account').fill(account);
  await page.locator('#login-password').fill(PASSWORD);
  await page.locator('#login-panel button[type=submit]').click();
  await expect(page.locator('.shell')).toBeVisible();
  await expect(page.locator('.sidebar').getByText('Connected', { exact: true })).toBeVisible();
}

const lock = (page: Page) => page.locator('.lock-button');

async function encrypt(page: Page): Promise<void> {
  await lock(page).click();
  await page.getByRole('switch', { name: 'Encrypt messages here' }).check();
  await page.keyboard.press('Escape');
  await expect(lock(page)).toHaveClass(/\bon\b/);
}

async function securitySettings(page: Page): Promise<void> {
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByRole('tab', { name: 'Security' }).click();
}

/** Every byte the server keeps: database, its journal, logs. */
function kept(dir: string): string {
  return readdirSync(dir, { recursive: true })
    .map((name) => join(dir, String(name)))
    .filter((path) => statSync(path).isFile())
    .map((path) => readFileSync(path).toString('latin1'))
    .join('\n');
}

test('a direct conversation is encrypted, also for somebody who is away', async ({ browser, server }) => {
  const [a, b] = [unique('alice'), unique('bob')];
  const bob = await person(browser, server, b);
  await expect(lock(bob)).toBeHidden();
  const alice = await person(browser, server, a);
  await open(alice, b);
  await encrypt(alice);
  await say(alice, b, 'Treffpunkt Bahnhof');
  await expect(line(alice, 'Treffpunkt Bahnhof').locator('.crypt-mark')).toBeVisible();
  await bob.getByRole('button', { name: new RegExp(a) }).click();
  await expect(line(bob, 'Treffpunkt Bahnhof')).toBeVisible();
  // It is on for bob, too: the answer is encrypted without a click.
  await expect(lock(bob)).toHaveClass(/\bon\b/);
  await say(bob, a, 'Gleis neun');
  await expect(line(alice, 'Gleis neun').locator('.crypt-mark')).toBeVisible();

  // Bob is away; the message and its keys wait for him.
  await bob.close();
  await say(alice, b, 'Zug hat Verspaetung');
  await expect(line(alice, 'Zug hat Verspaetung').locator('.crypt-mark')).toBeVisible();
  // More than a line of IRC holds.
  await composer(alice, b).fill(`Anfang ${'lang '.repeat(900)}Ende`);
  await composer(alice, b).press('Enter');
  await expect(line(alice, 'Anfang')).toBeVisible();

  const text = kept(server.dir);
  expect(text).toContain('ferrix-e2ee:');
  for (const secret of ['Treffpunkt', 'Gleis neun', 'Verspaetung', 'lang lang']) expect(text).not.toContain(secret);
});

test('what was read stays readable, can be found, and reactions are secret', async ({ browser, server }) => {
  const [a, b] = [unique('alice'), unique('bob')];
  const [alice, bob] = [await person(browser, server, a), await person(browser, server, b)];
  await open(alice, b);
  await encrypt(alice);
  await say(alice, b, 'Der Schatz liegt im Garten');
  await bob.getByRole('button', { name: new RegExp(a) }).click();
  const row = line(bob, 'Der Schatz');
  await row.hover();
  await row.getByRole('button', { name: 'React' }).click();
  await row.locator('.palette button').first().click();
  await expect(line(alice, 'Der Schatz').locator('.reaction')).toHaveText(/1/);

  // A new page has the keys no more, but the text.
  await login(bob, server, b);
  await open(bob, a);
  await expect(line(bob, 'Der Schatz liegt im Garten').locator('.reaction')).toBeVisible();
  await bob.keyboard.press('Control+Shift+F');
  await bob.locator('#search-text').fill('schatz garten');
  await bob.keyboard.press('Enter');
  await expect(bob.locator('.search-results .result')).toHaveCount(1);
  await bob.keyboard.press('Escape');

  // Deleted by its author, it is gone on the other side's disk, too.
  alice.on('dialog', (d) => void d.accept());
  await line(alice, 'Der Schatz').hover();
  await line(alice, 'Der Schatz').getByRole('button', { name: 'Delete' }).click();
  await expect(line(bob, 'Der Schatz')).toHaveCount(0);
  await bob.keyboard.press('Control+Shift+F');
  await bob.locator('#search-text').fill('schatz garten');
  await bob.keyboard.press('Enter');
  await expect(bob.getByText('No messages found')).toBeVisible();
});

/** The databases with encryption keys in this browser. */
const keyStores = (page: Page) => page.evaluate(async () => (await indexedDB.databases()).filter((d) => d.name?.startsWith('ferrix-e2ee')).length);

test('a logout and a deleted account leave no keys in the browser', async ({ browser, server }) => {
  const a = unique('alice');
  const alice = await person(browser, server, a);
  // Also not when another tab still has them open.
  const tab = await alice.context().newPage();
  await login(tab, server, a);
  await expect.poll(() => keyStores(alice)).toBe(1);
  await alice.getByRole('button', { name: 'Settings', exact: true }).click();
  await alice.getByRole('button', { name: 'Log out' }).click();
  await expect(alice.locator('#login-panel')).toBeVisible();
  await expect.poll(() => keyStores(alice)).toBe(0);
  await tab.close();

  await login(alice, server, a);
  await expect.poll(() => keyStores(alice)).toBe(1);
  await securitySettings(alice);
  alice.on('dialog', (d) => void d.accept());
  await alice.locator('details', { has: alice.locator('#account-drop') }).locator('summary').click();
  await alice.locator('#account-drop').fill(PASSWORD);
  await alice.getByRole('button', { name: 'Delete account' }).click();
  await expect(alice.locator('#login-panel')).toBeVisible();
  expect(await keyStores(alice)).toBe(0);
  await expect(alice.locator('.shell')).toHaveCount(0);
});

test('keys a logout could not delete are deleted by the next page', async ({ browser, server }) => {
  const a = unique('alice');
  const alice = await person(browser, server, a);
  const tab = await alice.context().newPage();
  // A tab that holds the keys and does not let go of them.
  await tab.goto(new URL('config.json', server.url).href);
  const hold = () =>
    tab.evaluate(async () => {
      const name = (await indexedDB.databases()).find((d) => d.name?.startsWith('ferrix-e2ee'))!.name!;
      await new Promise((resolve) => {
        const request = indexedDB.open(name);
        request.onsuccess = () => resolve(((window as unknown as { held: IDBDatabase }).held = request.result));
      });
    });
  await hold();
  await alice.getByRole('button', { name: 'Settings', exact: true }).click();
  await alice.getByRole('button', { name: 'Log out' }).click();
  await expect(alice.locator('#login-panel')).toBeVisible();
  // Nothing is in it any more, but it is there, and to be deleted.
  expect(await tab.evaluate(() => {
    const { held } = window as unknown as { held: IDBDatabase };
    return Promise.all(['meta', 'data'].map((store) => new Promise((resolve) => {
      const request = held.transaction(store).objectStore(store).count();
      request.onsuccess = () => resolve(request.result);
    })));
  })).toEqual([0, 0]);
  await tab.close();
  await alice.reload();
  await expect.poll(() => keyStores(alice)).toBe(0);
  await expect.poll(() => alice.evaluate(() => Object.keys(localStorage).filter((k) => k.startsWith('ferrix.e2ee.drop')))).toEqual([]);
  // And the account works here as before.
  await login(alice, server, a);
  await keysPublished(server, a);
  await expect.poll(() => keyStores(alice)).toBe(1);
});

test('a second device reads after its approval', async ({ browser, server }) => {
  const [a, b] = [unique('alice'), unique('bob')];
  const [alice, bob] = [await person(browser, server, a), await person(browser, server, b)];
  await open(alice, b);
  await encrypt(alice);
  await say(alice, b, 'vor dem Handy');
  await expect(line(alice, 'vor dem Handy').locator('.crypt-mark')).toBeVisible();

  const phone = await another(browser, server, a);
  await open(phone, b);
  await expect(phone.getByText('Encrypted message this device has no key for')).toBeVisible();
  await expect(phone.locator('.crypt-note')).toContainText('has to approve it');
  // Not a word goes out in the meantime.
  await say(phone, b, 'zu frueh');
  await expect(phone.locator('.outgoing.failed')).toContainText('has to approve it');

  await phone.locator('.crypt-note').getByRole('button', { name: 'Look' }).click();
  await expect(phone.locator('.crypt-device.other')).toContainText('Another device of your account');
  const code = await phone.locator('#crypt-settings .safety-number').innerText();
  await alice.getByRole('button', { name: 'Look' }).click();
  await alice.getByLabel('Code the new device shows').fill(code.replace(/\s+/g, ' '));
  await alice.getByRole('button', { name: 'Approve' }).click();
  await expect(phone.locator('#crypt-settings')).toContainText('This device can read and write');
  await phone.keyboard.press('Escape');
  await phone.locator('.outgoing').getByRole('button', { name: 'Try again' }).click();
  await expect(line(bob, 'zu frueh')).toHaveCount(0);
  await bob.getByRole('button', { name: new RegExp(a) }).click();
  await expect(line(bob, 'zu frueh')).toBeVisible();
  await alice.keyboard.press('Escape');
  await expect(line(alice, 'zu frueh')).toBeVisible();
  await say(bob, a, 'an beide');
  for (const page of [alice, phone]) await expect(line(page, 'an beide').locator('.crypt-mark')).toBeVisible();
  // New devices see no older messages.
  await expect(line(phone, 'vor dem Handy')).toHaveCount(0);
});

test('a new key is noticed, and nothing goes out until it is accepted', async ({ browser, server }) => {
  const [a, b] = [unique('alice'), unique('bob')];
  const [alice, bob] = [await person(browser, server, a), await person(browser, server, b)];
  await open(alice, b);
  await encrypt(alice);
  await say(alice, b, 'eins');
  await bob.getByRole('button', { name: new RegExp(a) }).click();
  await expect(line(bob, 'eins')).toBeVisible();
  const number = async (page: Page, account: string) => {
    await lock(page).click();
    await page.getByRole('button', { name: 'Compare keys' }).click();
    const sheet = page.getByRole('dialog', { name: `Is this really ${account}?` });
    return (await sheet.locator('.safety-number').innerText()).replace(/\s+/g, ' ');
  };
  expect(await number(alice, b)).toBe(await number(bob, a));
  for (const page of [alice, bob]) {
    await page.keyboard.press('Escape');
    await page.keyboard.press('Escape');
  }

  bob.on('dialog', (d) => void d.accept());
  await securitySettings(bob);
  await bob.getByRole('button', { name: 'Start over with a new key' }).click();
  await expect(alice.locator('.crypt-note')).toContainText('has changed');
  await say(alice, b, 'zwei');
  await expect(alice.locator('.outgoing.failed')).toContainText('has changed');
  await alice.locator('.crypt-note').getByRole('button', { name: 'Look' }).click();
  await alice.getByRole('button', { name: 'Compare keys' }).click();
  await alice.getByRole('button', { name: 'The numbers are the same' }).click();
  await expect(alice.locator('.safety-number')).toHaveCount(0);
  await alice.keyboard.press('Escape');
  await alice.locator('.outgoing').getByRole('button', { name: 'Try again' }).click();
  await bob.keyboard.press('Escape');
  await expect(line(bob, 'zwei')).toBeVisible();
});

test('a channel is encrypted for its members, and not for who left', async ({ browser, server, irc }) => {
  const [a, b, c] = [unique('alice'), unique('bob'), unique('carol')];
  const channel = `#${unique('geheim')}`;
  const pages = [await person(browser, server, a), await person(browser, server, b), await person(browser, server, c)];
  for (const page of pages) await open(page, channel);
  const [alice, bob, carol] = pages as [Page, Page, Page];
  const guest = await irc(unique('gast'), channel);
  await encrypt(alice);
  await say(alice, channel, 'fuer alle drei');
  for (const page of [bob, carol]) await expect(line(page, 'fuer alle drei').locator('.crypt-mark')).toBeVisible();
  // Somebody without support is told that there is something.
  await guest.expect(new RegExp(`PRIVMSG ${channel} :\\[Encrypted message`));
  await lock(alice).click();
  await expect(alice.getByText(`Cannot read (no account): ${guest.nick}`)).toBeVisible();
  await alice.keyboard.press('Escape');

  await carol.getByRole('button', { name: 'Leave channel' }).click();
  await expect(line(alice, `${c} left`)).toBeVisible();
  await say(alice, channel, 'nur noch zu zweit');
  await expect(line(bob, 'nur noch zu zweit')).toBeVisible();
  await open(carol, channel);
  await expect(line(carol, 'fuer alle drei')).toBeVisible();
  await expect(line(carol, 'nur noch zu zweit')).toHaveCount(0);
  await expect(carol.getByText('Encrypted message this device has no key for')).toBeVisible();
  await say(alice, channel, 'wieder zu dritt');
  await expect(line(carol, 'wieder zu dritt')).toBeVisible();
  // What an unaware client writes stands out.
  await guest.say(channel, 'offen gesagt');
  await expect(line(alice, 'offen gesagt').locator('.crypt-mark.bad')).toBeVisible();
});

test('a server that requires encryption gets nothing else', async ({ browser }, info) => {
  const server = new Ferrixd(25800 + info.parallelIndex * 10, '\n[e2ee]\nenabled = true\npolicy = "required"\n');
  await server.start();
  try {
    const [a, b] = [unique('alice'), unique('bob')];
    const [alice, bob] = [await person(browser, server, a), await person(browser, server, b)];
    const channel = `#${unique('alle')}`;
    for (const page of [alice, bob]) await open(page, channel);
    await expect(lock(alice)).toHaveClass(/\bon\b/);
    await say(alice, channel, 'ohne Schalter');
    await expect(line(bob, 'ohne Schalter').locator('.crypt-mark')).toBeVisible();
    await lock(alice).click();
    await expect(alice.getByRole('switch', { name: 'Encrypt messages here' })).toBeDisabled();
    await alice.keyboard.press('Escape');
    // Not to somebody who cannot read it, and not readable either.
    const guest = await (await browser.newContext()).newPage();
    await guest.goto(server.url);
    const nick = unique('gast');
    await guest.locator('#login-nick').fill(nick);
    await guest.getByRole('button', { name: 'Connect', exact: true }).click();
    await open(guest, channel);
    await say(guest, channel, 'im Klartext');
    await expect(guest.locator('.outgoing.failed')).toContainText('need an account');
    await open(alice, nick);
    await say(alice, nick, 'auch Klartext');
    await expect(alice.locator('.outgoing.failed')).toBeVisible();
    expect(kept(server.dir)).not.toMatch(/Klartext|ohne Schalter/);
  } finally {
    await server.destroy();
  }
});
