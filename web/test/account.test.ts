import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { changePassword, endLogins, minPasswordLength, ownDevices, registerBefore, resetPassword, verifyBefore } from '../src/account';
import { noteAccountRequired } from '../src/config';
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
    const config = { registration: true, calls: false, e2ee: false, websocketUrl: 'https://x/irc', minPasswordLength: 8, passwordReset: true, accountRequired: new Set<string>() };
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
    document.body.append(loginView(scope, { registration: true, calls: false, e2ee: false, minPasswordLength: 1, passwordReset: false, accountRequired: new Set() }, { account: 'alice' }, () => null, () => undefined));
    expect(document.querySelector<HTMLElement>('.forgot')?.hidden).toBe(true);
    scope.dispose();
  });

  it('has a counterpart for registering before connecting', async () => {
    answer = (line) =>
      line === 'REGISTER alice a@example.org secret-1' ? ':srv REGISTER VERIFICATION_REQUIRED alice :Check your mail' : line === 'REGISTER bob * secret-1' ? ':srv REGISTER SUCCESS bob :Created' : line.startsWith('REGISTER') ? ':srv FAIL REGISTER ACCOUNT_EXISTS carol :Account already exists' : line === 'VERIFY alice 4711' ? ':srv VERIFY SUCCESS alice :ok' : line.startsWith('VERIFY') ? ':srv FAIL VERIFY INVALID_CODE alice :Invalid' : undefined;
    expect(await registerBefore('wss://x/irc', 'alice', 'a@example.org', 'secret-1')).toEqual({ done: 'VERIFICATION_REQUIRED' });
    expect(await registerBefore('wss://x/irc', 'bob', '', 'secret-1')).toEqual({ done: 'SUCCESS' });
    expect((await registerBefore('wss://x/irc', 'carol', '', 'secret-1')).refused).toBe('Account already exists');
    expect((await verifyBefore('wss://x/irc', 'alice', '1')).refused).toBe('The code is wrong or has expired.');
    expect(await verifyBefore('wss://x/irc', 'alice', '4711')).toEqual({ done: 'VERIFIED' });
    // Neither logs in: the connection ends without a nick.
    expect(lines.some((l) => /^(NICK|USER|CAP END)/.test(l))).toBe(false);
  });

  it('waits 20 seconds for the answer, and no longer', async () => {
    vi.useFakeTimers();
    try {
      let late = 19_900;
      vi.stubGlobal('WebSocket', class extends Socket {
        override send(line: string) {
          if (line.startsWith('REGISTER')) setTimeout(() => this.onmessage?.({ data: ':srv REGISTER VERIFICATION_REQUIRED alice :sent' }), late);
        }
      });
      const slow = registerBefore('wss://x/irc', 'alice', 'a@example.org', 'secret-1');
      await vi.advanceTimersByTimeAsync(19_900);
      expect(await slow).toEqual({ done: 'VERIFICATION_REQUIRED' });
      late = 60_000;
      const never = registerBefore('wss://x/irc', 'alice', 'a@example.org', 'secret-1');
      await vi.advanceTimersByTimeAsync(20_000);
      expect((await never).refused).toContain('No answer');
    } finally {
      vi.useRealTimers();
    }
  });

  describe('whose code cannot be sent', () => {
    let socket: Socket;
    const closed = vi.fn();
    const required = ':srv REGISTER VERIFICATION_REQUIRED alice :sent';
    const failed = ':srv FAIL VERIFY DELIVERY_FAILED alice :Could not send';
    beforeEach(() => {
      closed.mockClear();
      vi.stubGlobal('WebSocket', class extends Socket {
        constructor() {
          super();
          socket = this;
        }
        override close() {
          closed();
          this.onclose?.();
        }
        onclose?: () => void;
      });
    });
    const register = (tell: () => void, until: AbortSignal) => registerBefore('wss://x/irc', 'alice', 'a@example.org', 'secret-1', { tell, until });
    const hear = (data: string) => socket.onmessage?.({ data });

    it('is told later, once, on the connection that stays for it', async () => {
      answer = (line) => (line.startsWith('REGISTER') ? required : undefined);
      const tell = vi.fn();
      expect(await register(tell, new AbortController().signal)).toEqual({ done: 'VERIFICATION_REQUIRED' });
      expect(closed).not.toHaveBeenCalled();
      hear('PING :still-there');
      expect(lines.at(-1)).toMatch(/^PONG :?still-there$/);
      // Neither of these says that.
      hear(':srv NOTICE * :Something else\r\n:srv FAIL VERIFY INVALID_CODE alice :Invalid');
      hear(':srv FAIL REGISTER ACCOUNT_EXISTS alice :Exists');
      expect(tell).not.toHaveBeenCalled();
      hear(failed);
      hear(failed);
      expect(tell).toHaveBeenCalledOnce();
      expect(closed).toHaveBeenCalled();
    });

    it('is told also when it fails at once', async () => {
      answer = (line) => (line.startsWith('REGISTER') ? `${required}\r\n${failed}` : undefined);
      const tell = vi.fn();
      expect(await register(tell, new AbortController().signal)).toEqual({ done: 'VERIFICATION_REQUIRED' });
      expect(tell).toHaveBeenCalledOnce();
    });

    it('is not told any more once the screen is left, and the connection ends', async () => {
      answer = (line) => (line.startsWith('REGISTER') ? required : undefined);
      const tell = vi.fn();
      const left = new AbortController();
      await register(tell, left.signal);
      left.abort();
      expect(closed).toHaveBeenCalledOnce();
      hear(failed);
      expect(tell).not.toHaveBeenCalled();
    });

    it('needs no connection after any other answer', async () => {
      for (const last of [':srv REGISTER SUCCESS alice :ok', ':srv FAIL REGISTER ACCOUNT_EXISTS alice :Exists']) {
        closed.mockClear();
        answer = (line) => (line.startsWith('REGISTER') ? last : undefined);
        await register(() => undefined, new AbortController().signal);
        expect(closed).toHaveBeenCalledOnce();
      }
      // Nor if it was left while waiting for the answer.
      closed.mockClear();
      answer = (line) => (line.startsWith('REGISTER') ? required : undefined);
      await register(() => undefined, AbortSignal.abort());
      expect(closed).toHaveBeenCalledOnce();
    });

    it('is not told that when only the connection is lost', async () => {
      answer = (line) => (line.startsWith('REGISTER') ? required : undefined);
      const tell = vi.fn();
      await register(tell, new AbortController().signal);
      (socket as Socket & { onclose?: () => void }).onclose?.();
      expect(tell).not.toHaveBeenCalled();
    });
  });

  it('says so when the server does not answer', async () => {
    answer = () => undefined;
    expect((await resetPassword('wss://x/irc', 'alice', undefined, undefined, 5)).refused).toContain('No answer');
  });
});

describe('a server that requires an account', () => {
  // (The test DOM does not take `wss:` for an address.)
  const here = 'https://x/irc';
  const config = { registration: true, accountRequired: new Set([here]), calls: false, e2ee: false, minPasswordLength: 1, passwordReset: false };
  const tabs = () => [...document.querySelectorAll<HTMLElement>('[role=tab]')].filter((x) => !x.hidden).map((x) => x.textContent);
  const selected = () => document.querySelector('[aria-selected=true]')?.textContent;
  const type = (id: string, value: string) => {
    const input = document.getElementById(id) as HTMLInputElement;
    input.value = value;
    input.dispatchEvent(new Event('input'));
  };

  it('offers login and registration, but no guest session', () => {
    const scope = new Scope();
    document.body.append(loginView(scope, { ...config, websocketUrl: here }, {}, () => null, () => undefined));
    expect(tabs()).toEqual(['Log in with an account', 'Create an account']);
    expect(selected()).toBe('Log in with an account');
    expect(document.body.textContent).toContain('only be used with an account');
    // The arrow keys do not lead there either.
    const list = document.querySelector('[role=tablist]')!;
    for (const left of ['Create an account', 'Log in with an account']) {
      list.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowLeft' }));
      expect(selected()).toBe(left);
    }
    scope.dispose();
  });

  it('takes one attempt at a time while an account is registered', async () => {
    const answers: (() => void)[] = [];
    const submit = vi.fn(() => new Promise<void>((resolve) => answers.push(resolve)));
    const retry = vi.fn();
    const scope = new Scope();
    document.body.append(loginView(scope, config, { url: here, nick: 'alice', account: 'alice' }, () => null, submit, retry, 'register'));
    const form = document.querySelector('form')!;
    const again = [...form.querySelectorAll('button')].find((b) => b.textContent === 'Try again with the saved login')!;
    const send = () => form.dispatchEvent(new Event('submit', { cancelable: true }));
    send();
    expect(form.inert).toBe(true);
    // Neither once more, nor a login instead.
    send();
    document.querySelector<HTMLElement>('#login-tab-account')!.click();
    send();
    again.click();
    expect([submit.mock.calls.length, retry.mock.calls.length]).toEqual([1, 0]);
    answers[0]!();
    await settled();
    expect(form.inert).toBe(false);
    send();
    expect(submit).toHaveBeenCalledTimes(2);
    scope.dispose();
  });

  it('leaves the form as it is after a login that says nothing about its end', () => {
    const submit = vi.fn();
    const scope = new Scope();
    document.body.append(loginView(scope, config, { url: here, account: 'alice' }, () => null, submit));
    const form = document.querySelector('form')!;
    form.dispatchEvent(new Event('submit', { cancelable: true }));
    form.dispatchEvent(new Event('submit', { cancelable: true }));
    expect([submit.mock.calls.length, form.inert]).toEqual([2, false]);
    scope.dispose();
  });

  it('is no reason to ask for an account on another one', () => {
    const scope = new Scope();
    document.body.append(loginView(scope, config, { url: here }, () => null, () => undefined));
    const hint = [...document.querySelectorAll<HTMLElement>('.login-hint')].find((x) => x.textContent?.includes('only be used'))!;
    expect([tabs().length, hint.hidden]).toEqual([2, false]);
    type('login-url', 'https://y/irc');
    expect([tabs().length, hint.hidden]).toEqual([3, true]);
    document.querySelector<HTMLElement>('#login-tab-nick')!.click();
    expect(selected()).toBe('Connect without an account');
    // And back, with a blank typed along: not left on the hidden tab.
    type('login-url', ` ${here} `);
    expect([tabs().length, hint.hidden, selected()]).toEqual([2, false, 'Log in with an account']);
    scope.dispose();
  });

  it('lets a code left for later be entered from the login screen', async () => {
    const lines: string[] = [];
    vi.stubGlobal('WebSocket', class {
      onopen?: () => void;
      onmessage?: (event: { data: string }) => void;
      constructor() {
        queueMicrotask(() => this.onopen?.());
      }
      send(line: string) {
        lines.push(line.trim());
        if (line.startsWith('VERIFY')) queueMicrotask(() => this.onmessage?.({ data: line.includes(' 4711') ? ':srv VERIFY SUCCESS alice :ok' : ':srv FAIL VERIFY INVALID_CODE alice :Invalid' }));
      }
      close() {}
    });
    const scope = new Scope();
    document.body.append(loginView(scope, config, { url: here }, () => null, () => undefined));
    const link = document.querySelector<HTMLButtonElement>('.enter-code')!;
    // Whose code it is has to be known.
    link.click();
    expect(document.querySelector('#verify-code')).toBeNull();
    type('login-account', 'alice');
    link.click();
    const submit = async (code: string) => {
      type('verify-code', code);
      document.querySelector('form')!.dispatchEvent(new Event('submit', { cancelable: true }));
      await settled();
      await settled();
    };
    await submit('1');
    expect(document.querySelector('[role=alert]')!.textContent).toBe('The code is wrong or has expired.');
    await submit('4711');
    expect(lines.filter((l) => l.startsWith('VERIFY'))).toEqual(['VERIFY alice 1', 'VERIFY alice 4711']);
    // Back at the login, where only the password is missing.
    expect((document.getElementById('login-account') as HTMLInputElement).value).toBe('alice');
    expect(document.activeElement?.id).toBe('login-password');
    // It can be left again, too.
    link.click();
    [...document.querySelectorAll('button')].find((b) => b.textContent === 'Verify later')!.click();
    expect(document.activeElement).toBe(link);
    // Also while the answer is on its way, which is of no interest then.
    link.click();
    type('verify-code', '4711');
    document.querySelector('form')!.dispatchEvent(new Event('submit', { cancelable: true }));
    [...document.querySelectorAll('button')].find((b) => b.textContent === 'Verify later')!.click();
    await settled();
    await settled();
    expect(lines.filter((l) => l === 'VERIFY alice 4711')).toHaveLength(2);
    expect(document.activeElement).toBe(link);
    scope.dispose();
    vi.unstubAllGlobals();
  });

  it('is offered to enter a code only where there are codes', () => {
    const hidden = (more: object, url = here) => {
      const scope = new Scope();
      document.body.replaceChildren(loginView(scope, { ...config, ...more }, { url, account: 'alice' }, () => null, () => undefined));
      const link = document.querySelector<HTMLElement>('.enter-code')!;
      const onAccount = link.hidden;
      document.querySelector<HTMLElement>('#login-tab-register')!.click();
      expect(link.hidden).toBe(true);
      scope.dispose();
      return onAccount;
    };
    // Also without the reset of passwords, and where guests are welcome.
    expect(hidden({ emailVerification: true, passwordReset: false }, 'https://y/irc')).toBe(false);
    expect(hidden({ emailVerification: false })).toBe(true);
    // Not known: only where one is stuck without it.
    expect(hidden({})).toBe(false);
    expect(hidden({}, 'https://y/irc')).toBe(true);
  });

  it('is so for as long as it says so', () => {
    const { chat, feed } = fakeChat();
    const { client } = chat;
    const servers = { ...config, accountRequired: new Set(['https://y/irc']) };
    client.onMessage((msg) => void (msg.command === '005' && noteAccountRequired(servers, here, client.isupport)));
    const after = (tokens: string) => {
      feed(`:srv 005 me ${tokens} :are supported by this server`);
      // The other one has nothing to do with it.
      expect(servers.accountRequired.has('https://y/irc')).toBe(true);
      return servers.accountRequired.has(here);
    };
    expect(after('NICKLEN=30')).toBe(false);
    expect(after('draft/ACCOUNTREQUIRED')).toBe(true);
    // Something else changes, then this.
    expect(after('-VAPID')).toBe(true);
    expect(after('-draft/ACCOUNTREQUIRED')).toBe(false);
    expect(after('draft/ACCOUNTREQUIRED')).toBe(true);
  });

  it('is recognised when it refuses the connection', () => {
    const { chat, feed } = fakeChat();
    expect(() => feed(':srv FAIL * ACCOUNT_REQUIRED :You must log in')).toThrow('only be used with an account');
    expect(chat.client.accountRequired).toBe(true);
  });
});
