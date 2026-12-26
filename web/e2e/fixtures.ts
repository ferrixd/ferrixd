/** What the browser tests share: a server per worker, and the ways into the app. */

import { type BrowserContext, type Page, expect, test as base } from '@playwright/test';

import { IrcUser } from './irc.ts';
import { Ferrixd } from './server.ts';

let count = 0;
/** A name nobody had before (servers are shared by a worker's tests). */
export const unique = (name: string): string => `${name}${process.pid.toString(36)}${(count++).toString(36)}`;

interface Fixtures {
  /** Connects other people over plain IRC, and closes them afterwards. */
  irc: (nick: string, ...channels: string[]) => Promise<IrcUser>;
  /** Watches every page of a test, also those it opens itself. */
  noErrors: void;
}

export const test = base.extend<Fixtures, { server: Ferrixd }>({
  server: [
    // eslint-disable-next-line no-empty-pattern
    async ({}, use, info) => {
      const server = new Ferrixd(24300 + info.parallelIndex * 10);
      await server.start();
      await use(server);
      await server.destroy();
    },
    { scope: 'worker' },
  ],
  irc: async ({ server }, use) => {
    const users: IrcUser[] = [];
    await use(async (nick, ...channels) => {
      const user = await IrcUser.connect(server.ircPort, nick, ...channels);
      users.push(user);
      return user;
    });
    for (const user of users) user.close();
  },
  noErrors: [
    async ({ browser }, use, info) => {
      const errors: string[] = [];
      // What happened, for the log of a test that fails: warnings, and the
      // commands (without what is in them) about encryption keys.
      const story: string[] = [];
      const start = Date.now();
      let pages = 0;
      const watch = (context: BrowserContext) =>
        context.on('page', (page) => {
          const id = ++pages;
          let last = '';
          const tell = (text: string) => {
            if (text !== last) story.push(`${((Date.now() - start) / 1000).toFixed(2)} page ${id}: ${text.slice(0, 200)}`);
            last = text;
          };
          page.on('pageerror', (e) => errors.push(e.message));
          page.on('console', (m) => ['warning', 'error'].includes(m.type()) && tell(m.text()));
          page.on('websocket', (socket) => {
            tell('connected');
            const see = (way: string) => ({ payload }: { payload: string | Buffer }) => {
              const verb = /(?:^|\s)((?:FAIL )?KEYS [A-Z_]+|REGISTER SUCCESS|90[01] )/.exec(String(payload))?.[1];
              if (verb) tell(`${way} ${verb}`);
            };
            socket.on('framesent', see('>'));
            socket.on('framereceived', see('<'));
            socket.on('close', () => tell('disconnected'));
          });
        });
      browser.on('context', watch);
      await use();
      browser.off('context', watch);
      if (info.status !== info.expectedStatus) console.log(`${info.title}:\n${story.slice(-150).join('\n')}`);
      // Whatever a test looks at: nothing may throw meanwhile.
      expect(errors).toEqual([]);
    },
    { auto: true },
  ],
});

export { expect };

/** Log in without an account. */
export async function connect(page: Page, server: Ferrixd, nick: string): Promise<void> {
  await page.goto(server.url);
  await page.locator('#login-nick').fill(nick);
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect(page.getByRole('heading', { name: /^Welcome to/ })).toBeVisible();
}

/** Create an account and enter with it. With `remember`, a reload or another
 * tab finds the login from here on. */
export async function register(page: Page, server: Ferrixd, account: string, password: string, remember = false): Promise<void> {
  await page.goto(server.url);
  await page.getByRole('tab', { name: 'Create an account' }).click();
  await page.locator('#login-account').fill(account);
  await page.locator('#login-password').fill(password);
  if (remember) await page.locator('#login-remember').check();
  await page.locator('#login-panel button[type=submit]').click();
  await expect(page.locator('.shell')).toBeVisible();
  // The app shows before the server has answered `REGISTER`. The login token
  // (`LOGIN_TOKEN_PREFIX` in `src/irc/client.ts`) is asked for and saved after.
  if (remember) await expect.poll(() => page.evaluate(() => localStorage.getItem('ferrix.login'))).toContain('fxlt1.');
}

/** Open (and join) a channel, or a conversation with someone, with the switcher. */
export async function open(page: Page, name: string): Promise<void> {
  await page.keyboard.press('Control+k');
  await page.locator('.switcher-input').fill(name.startsWith('#') ? name : `@${name}`);
  await page.keyboard.press('Enter');
  await expect(composer(page, name)).toBeVisible();
}

/** Until a browser of `account` has published its encryption keys, others
 * than `before` (which it gives back). What is written before that is not
 * for it. */
export async function keysPublished(server: Ferrixd, account: string, before?: string): Promise<string> {
  const user = await IrcUser.connect(server.ircPort, unique('keys'));
  try {
    let keys = '';
    await expect
      .poll(() => {
        user.send(`KEYS DEVICES ${account}`);
        // `KEYS DEVICE <account> <device> <identity key> <prekeys left>`
        keys = user.lines.findLast((l) => l.includes('KEYS DEVICE '))?.split('KEYS DEVICE ')[1]?.split(' ')[2] ?? '';
        return keys !== '' && keys !== before;
      }, { message: `keys of ${account}` })
      .toBe(true);
    return keys;
  } finally {
    user.close();
  }
}

export const composer = (page: Page, name: string) => page.getByRole('textbox', { name: `Message ${name}` });

export async function say(page: Page, name: string, text: string): Promise<void> {
  await composer(page, name).fill(text);
  await composer(page, name).press('Enter');
}

/** A message row by its text. */
export const line = (page: Page, text: string) => page.locator('.line').filter({ hasText: text });
