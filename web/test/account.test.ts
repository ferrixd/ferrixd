import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { changePassword, endLogins, minPasswordLength, ownDevices, resetPassword } from '../src/account';
import type { Message } from '../src/irc/message';
import { accountSettings } from '../src/ui/account-settings';
import { Scope } from '../src/ui/dom';
import { type LoginResult, loginView } from '../src/ui/login';
import { fakeChat, serve, settled } from './helpers';

function loggedIn(answer: (msg: Message) => string[] | undefined) {
  const fake = fakeChat();
  serve(fake, answer);
  fake.chat.client.state.value = 'connected';
  fake.chat.client.account.value = 'alice';
  fake.chat.client.available.set('draft/account-registration', 'before-connect,min-password-length=10');
  return fake;
}
const plain = (sent: string[]) => sent.map((l) => l.replace(/^@\S+ /, ''));
const shown = ({ chat }: ReturnType<typeof fakeChat>) => JSON.stringify([chat.toasts.value.map((x) => x.text), chat.buffers.value.flatMap((b) => b.lines.value.map((l) => l.text))]);

/** The settings, filled in and sent like a user does. */
function settings(fake: ReturnType<typeof fakeChat>) {
  const events = { loginsEnded: vi.fn(), deleted: vi.fn() };
  const scope = new Scope();
  const view = accountSettings(scope, fake.chat, events);
  document.body.append(view);
  const fill = (id: string, value: string) => {
    const input = document.getElementById(id) as HTMLInputElement;
    input.value = value;
    input.dispatchEvent(new Event('input'));
  };
  const send = async (id: string) => {
    document.getElementById(id)?.closest('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    await settled();
    await settled();
  };
  return { events, view, fill, send, end: () => (scope.dispose(), view.remove()) };
}

afterEach(() => {
  vi.unstubAllGlobals();
  document.body.replaceChildren();
});

describe('the devices', () => {
  const session = (n: number, tags: string, lines: string[]) => [`@batch=w;obby.world/since=2026-12-26T10:00:00.000Z${tags} :srv BATCH +s${n} obby.world/whois-session ${n} 2`, ...lines.map((l) => `@batch=s${n} :srv ${l}`), `@batch=w :srv BATCH -s${n}`];

  it('are listed with where they are and when they were active, this one first', async () => {
    const { chat, feed, sent } = loggedIn(() => undefined);
    (chat.client as unknown as { caps: Set<string> }).caps.add('labeled-response').add('obby.world/whois');
    const asked = ownDevices(chat.client, 1_800_000_000_000);
    const label = /label=(\w+)/.exec(sent.at(-1) ?? '')?.[1];
    expect(sent.at(-1)).toContain('WHOIS me');
    feed(
      `@label=${label} :srv BATCH +w obby.world/whois me`,
      '@batch=w :srv 311 me me ~me cloak * :me',
      ...session(1, '', ['378 me me :is connecting from ~me@home.example 192.0.2.1', '317 me me 60 1799990000 :seconds idle, signon time']),
      ...session(2, ';ferrix.chat/this-connection', ['378 me me :is connecting from ~me@192.0.2.2 192.0.2.2', '671 me me :is using a secure connection', '317 me me 0 1799999000 :seconds idle, signon time']),
      '@batch=w :srv 318 me me :End of /WHOIS list',
      ':srv BATCH -w',
    );
    expect(await asked).toEqual([
      { here: true, since: 1_799_999_000_000, active: 1_800_000_000_000, address: '192.0.2.2', secure: true },
      { here: false, since: 1_799_990_000_000, active: 1_799_999_940_000, address: 'home.example', secure: false },
    ]);
    // Asked by the page, not by the person: nothing to read in a conversation.
    expect(shown({ chat } as ReturnType<typeof fakeChat>)).not.toContain('home.example');
  });

  it('are asked for each time they are looked at', async () => {
    const fake = loggedIn(() => undefined);
    (fake.chat.client as unknown as { caps: Set<string> }).caps.add('labeled-response').add('obby.world/whois');
    const { view, end } = settings(fake);
    const asked = () => fake.sent.filter((l) => l.includes('WHOIS')).length;
    const part = view.querySelector<HTMLDetailsElement>('#account-devices')!;
    expect(asked()).toBe(0);
    for (const [open, times] of [[true, 1], [false, 1], [true, 2]] as const) {
      part.open = open;
      await new Promise((r) => setTimeout(r, 10));
      expect(asked()).toBe(times);
    }
    end();
  });

  it('come from an answer about several users, too', async () => {
    const { chat, feed, sent } = loggedIn(() => undefined);
    (chat.client as unknown as { caps: Set<string> }).caps.add('labeled-response').add('obby.world/whois');
    const answer = chat.client.request('WHOIS', ['me,bob']);
    const label = /label=(\w+)/.exec(sent.at(-1) ?? '')?.[1];
    feed(
      `@label=${label} :srv BATCH +l labeled-response`,
      ...['me', 'bob'].flatMap((nick) => [`@batch=l :srv BATCH +${nick} obby.world/whois ${nick}`, `@batch=${nick} :srv 311 me ${nick} ~u h * :${nick}`, `@batch=l :srv BATCH -${nick}`]),
      ':srv BATCH -l',
    );
    expect((await answer).map((m) => m.params[1])).toEqual(['me', 'bob']);
  });

  it('are not shown by a server that does not tell', () => {
    const fake = loggedIn(() => undefined);
    const { view, end } = settings(fake);
    expect(view.querySelector<HTMLElement>('.device-list')?.hidden).toBe(true);
    expect(fake.sent.some((l) => l.includes('WHOIS'))).toBe(false);
    end();
  });
});

describe('the account settings', () => {
  it('change the password, which shows up nowhere', async () => {
    const fake = loggedIn((msg) => (msg.params[0] !== 'PASSWORD' ? undefined : msg.params[1] === 'old-secret' ? [':srv NOTE ACCOUNT PASSWORD_CHANGED alice :Password changed'] : [':srv FAIL ACCOUNT INVALID_PASSWORD alice :Current password is wrong']));
    const { events, view, fill, send, end } = settings(fake);
    expect((document.getElementById('account-new') as HTMLInputElement).minLength).toBe(10);
    fill('account-old', 'typo-secret');
    fill('account-new', 'new-secret-1');
    fill('account-new-again', 'new-secret-1');
    await send('account-new');
    expect(view.textContent).toContain('The current password is wrong.');
    expect(events.loginsEnded).not.toHaveBeenCalled();
    fill('account-old', 'old-secret');
    await send('account-new');
    expect(plain(fake.sent)).toContain('ACCOUNT PASSWORD old-secret new-secret-1');
    // This browser needs a new login token: the old ones have ended.
    expect(events.loginsEnded).toHaveBeenCalledWith('new-secret-1');
    expect(shown(fake)).not.toMatch(/secret|Password changed/);
    expect((document.getElementById('account-old') as HTMLInputElement).value).toBe('');
    end();
  });

  it('change the e-mail address once its code is entered', async () => {
    let address = 'a@example.org';
    const fake = loggedIn((msg) => {
      if (msg.command === 'VERIFY') {
        address = 'b@example.org';
        return [':srv VERIFY SUCCESS alice :Verified'];
      }
      if (msg.params[0] === 'INFO') return [`:srv NOTE ACCOUNT INFO alice email :${address}`];
      return msg.params[0] === 'EMAIL' ? [':srv NOTE ACCOUNT VERIFICATION_REQUIRED alice :A code was sent'] : undefined;
    });
    const { view, fill, send, end } = settings(fake);
    await settled();
    expect(view.textContent).toContain('a@example.org');
    fill('account-email', 'b@example.org');
    await send('account-email');
    fill('account-code', '123456');
    await send('account-code');
    await settled();
    expect(plain(fake.sent)).toEqual(expect.arrayContaining(['ACCOUNT EMAIL b@example.org', 'VERIFY alice 123456']));
    expect(view.textContent).toContain('Your address: b@example.org');
    end();
  });

  it('delete the account only when asked twice and with the password', async () => {
    const fake = loggedIn((msg) => (msg.params[0] === 'DROP' ? [':srv NOTE ACCOUNT DROPPED alice :Account deleted'] : undefined));
    const { events, fill, send, end } = settings(fake);
    fill('account-drop', 'secret');
    vi.stubGlobal('confirm', () => false);
    await send('account-drop');
    expect(events.deleted).not.toHaveBeenCalled();
    expect(plain(fake.sent).some((l) => l.includes('DROP'))).toBe(false);
    vi.stubGlobal('confirm', () => true);
    await send('account-drop');
    expect(plain(fake.sent)).toContain('ACCOUNT DROP secret');
    expect(events.deleted).toHaveBeenCalledOnce();
    end();
  });

  it('end the logins of other devices', async () => {
    const { chat, sent } = loggedIn((msg) => [msg.params[0] === 'TOKEN' ? ':srv NOTE ACCOUNT TOKEN_REVOKED alice :x' : ':srv NOTE ACCOUNT LOGINTOKEN_REVOKED alice :x']);
    expect(await endLogins(chat.client)).toEqual({ done: 'TOKEN_REVOKED' });
    expect(plain(sent)).toEqual(['ACCOUNT LOGINTOKEN REVOKE *', 'ACCOUNT TOKEN REVOKE']);
  });

  it('know the least length, and what cannot be sent', async () => {
    const { chat } = loggedIn(() => undefined);
    expect(minPasswordLength(chat.client)).toBe(10);
    expect(minPasswordLength({ available: new Map() })).toBe(1);
    expect((await changePassword(chat.client, 'two words', 'x')).refused).toContain('spaces');
  });
});

describe('a forgotten password', () => {
  const lines: string[] = [];
  let answer = (_line: string): string | undefined => undefined;
  class Socket {
    onopen?: () => void;
    onmessage?: (e: { data: string }) => void;
    constructor() {
      queueMicrotask(() => this.onopen?.());
    }
    send(line: string) {
      lines.push(line);
      const reply = answer(line);
      if (reply) queueMicrotask(() => this.onmessage?.({ data: reply }));
    }
    close() {}
  }
  beforeEach(() => {
    lines.length = 0;
    vi.stubGlobal('WebSocket', Socket);
  });

  it('is reset with a code, from the login screen', async () => {
    answer = (line) =>
      line === 'ACCOUNT RESET alice' ? ':srv NOTE ACCOUNT RESET_REQUESTED alice :sent' : line === 'ACCOUNT RESET alice 4711 new-password' ? ':srv NOTE ACCOUNT PASSWORD_CHANGED alice :ok' : line.startsWith('ACCOUNT') ? ':srv FAIL ACCOUNT INVALID_CODE alice :Invalid' : undefined;
    const scope = new Scope();
    // (The test DOM does not take `wss:` for an address.)
    const config = { registration: true, calls: false, e2ee: false, websocketUrl: 'https://x/irc', minPasswordLength: 8, passwordReset: true };
    document.body.append(loginView(scope, config, { account: 'alice' }, () => null, (_result: LoginResult) => undefined));
    const submit = async () => {
      document.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
      await settled();
      await settled();
    };
    const fill = (id: string, value: string) => ((document.getElementById(id) as HTMLInputElement).value = value);
    document.querySelector<HTMLButtonElement>('.forgot')?.click();
    await submit();
    expect(document.body.textContent).toContain('a code is on its way');
    fill('reset-code', '0000');
    fill('reset-password', 'new-password');
    fill('reset-password-again', 'new-password');
    await submit();
    expect(document.body.textContent).toContain('The code is wrong or has expired.');
    fill('reset-code', '4711');
    await submit();
    // Back at the login, with the account filled in.
    expect((document.getElementById('login-account') as HTMLInputElement).value).toBe('alice');
    scope.dispose();
  });

  it('is only offered where the server can send e-mail', () => {
    const scope = new Scope();
    document.body.append(loginView(scope, { registration: true, calls: false, e2ee: false, minPasswordLength: 1, passwordReset: false }, { account: 'alice' }, () => null, () => undefined));
    expect(document.querySelector<HTMLElement>('.forgot')?.hidden).toBe(true);
    scope.dispose();
  });

  it('says so when the server does not answer', async () => {
    answer = () => undefined;
    expect((await resetPassword('wss://x/irc', 'alice', undefined, undefined, 5)).refused).toContain('No answer');
  });
});
