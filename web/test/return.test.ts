/** What a new connection, or a new visit, finds as it was. */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { notify } from '../src/notify';
import { forgetPeople } from '../src/remember';
import type { Chat } from '../src/state';
import { fakeChat, serve, settled } from './helpers';

const names = (chat: Chat, kind: string) => chat.buffers.value.filter((b) => b.kind === kind).map((b) => b.name.value);
const welcome = (nick = 'me') => [`:srv 001 ${nick} :Welcome`, `:srv 422 ${nick} :No MOTD`];

/** A chat logged in as `account`, with its welcome done. */
function visit(account: string | null, targets: [string, string][] = []) {
  const fake = fakeChat();
  serve(fake, (msg) => (msg.command === 'CHATHISTORY' && msg.params[0] === 'TARGETS' ? targets.filter(([, time]) => `timestamp=${time}` > (msg.params[1] ?? '')).map(([name, time]) => `:srv CHATHISTORY TARGETS ${name} ${time}`) : undefined));
  if (account) fake.feed(`:srv 900 me me!u@h ${account} :You are now logged in`);
  fake.chat.client.state.value = 'connected';
  fake.feed(...welcome());
  return fake;
}

describe('direct conversations', () => {
  beforeEach(() => localStorage.clear());

  it('are there again on the next visit, in the same order', async () => {
    const first = visit('alice');
    await settled();
    first.chat.openQuery('bob');
    first.chat.openQuery('ann');
    expect(names(first.chat, 'query')).toHaveLength(2);
    expect(names(visit('alice').chat, 'query')).toEqual(names(first.chat, 'query'));
    // Somebody else's are not.
    expect(names(visit('carol').chat, 'query')).toEqual([]);
  });

  it('are found when somebody wrote in the meantime', async () => {
    const { chat } = visit('alice', [['dave', '2026-12-20T10:00:00.000Z'], ['#c', '2026-12-20T11:00:00.000Z'], ['eve', '2026-12-21T10:00:00.000Z']]);
    vi.useFakeTimers({ now: Date.parse('2026-12-23T00:00:00Z'), toFake: ['Date'] });
    await settled();
    await settled();
    vi.useRealTimers();
    expect(names(chat, 'query').sort()).toEqual(['dave', 'eve']);
  });

  it('stay closed until something new is said', async () => {
    const at = new Date(Date.now() - 60_000).toISOString();
    const first = visit('alice');
    await settled();
    first.feed(`@msgid=a;time=${at} :bob!b@h PRIVMSG me :hi`);
    first.chat.part(first.chat.find('bob')!);
    const second = visit('alice', [['bob', at]]);
    await settled();
    await settled();
    expect(names(second.chat, 'query')).toEqual([]);
    const third = visit('alice', [['bob', new Date(Date.now() - 1000).toISOString()]]);
    await settled();
    await settled();
    expect(names(third.chat, 'query')).toEqual(['bob']);
  });

  it('and channel keys are forgotten by a logout', async () => {
    const { chat, feed } = visit('alice');
    await settled();
    chat.openQuery('bob');
    chat.join('#c', 'secret');
    feed(':me!u@h JOIN #c');
    expect(localStorage.getItem('ferrix.channelKeys')).toContain('secret');
    forgetPeople();
    expect(JSON.stringify({ ...localStorage })).not.toMatch(/bob|secret/);
  });
});

describe('a channel with a key', () => {
  beforeEach(() => localStorage.clear());

  it('is joined with it again after a reconnect and on the next visit', () => {
    const { chat, feed, sent } = visit(null);
    chat.join('#c', 'secret');
    feed(':me!u@h JOIN #c');
    sent.length = 0;
    feed(...welcome());
    expect(sent).toContain('JOIN #c secret');
    const next = visit(null);
    expect(next.sent).toContain('JOIN #c secret');
  });

  it('asks for the new key when it was changed, and gives up when told to', () => {
    const { chat, feed, sent } = visit(null);
    chat.join('#c', 'old');
    feed(':me!u@h JOIN #c');
    feed(...welcome());
    feed(':srv 475 me #c :Cannot join channel (+k)');
    expect(chat.keyWanted.value).toEqual(['#c']);
    chat.answerKey('#c', 'new');
    expect(sent.at(-1)).toBe('JOIN #c new');
    feed(':me!u@h JOIN #c');
    expect(localStorage.getItem('ferrix.channelKeys')).toContain('new');
    feed(':srv 475 me #d :Cannot join channel (+k)');
    chat.answerKey('#d', null);
    expect(chat.keyWanted.value).toEqual([]);
    expect(localStorage.getItem('ferrix.channels')).not.toContain('#d');
  });

  it('follows a key changed while in the channel', () => {
    const { chat, feed } = visit(null);
    chat.join('#c');
    feed(':me!u@h JOIN #c', ':op!o@h MODE #c +k fresh');
    expect(localStorage.getItem('ferrix.channelKeys')).toContain('fresh');
    feed(':op!o@h MODE #c -k fresh');
    expect(localStorage.getItem('ferrix.channelKeys')).toBeNull();
  });
});

describe('the nick after a reconnect', () => {
  class Socket {
    static OPEN = 1;
    static all: Socket[] = [];
    readyState = 1;
    sent: string[] = [];
    onopen?: () => void;
    onmessage?: (e: { data: string }) => void;
    onclose?: () => void;
    constructor() {
      Socket.all.push(this);
    }
    send(line: string) {
      this.sent.push(line);
    }
    close() {
      this.readyState = 3;
    }
    says(...lines: string[]) {
      for (const data of lines) this.onmessage?.({ data });
    }
  }
  beforeEach(() => {
    vi.useFakeTimers();
    Socket.all = [];
    vi.stubGlobal('WebSocket', Socket);
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  async function connected() {
    const { IrcClient } = await import('../src/irc/client');
    const client = new IrcClient();
    client.connect({ url: 'wss://x/irc', nick: 'alice' });
    const login = async () => {
      const socket = Socket.all.at(-1)!;
      socket.onopen?.();
      const nick = socket.sent.findLast((l) => l.startsWith('NICK'))?.slice(5) ?? '';
      socket.says(':srv CAP * LS :', `:srv 001 ${nick} :Welcome`);
      return socket;
    };
    const again = async () => {
      const socket = Socket.all.at(-1)!;
      socket.readyState = 3;
      socket.onclose?.();
      await vi.advanceTimersByTimeAsync(120_000);
      return login();
    };
    return { client, socket: await login(), again };
  }

  it('is the one chosen last', async () => {
    const { client, socket, again } = await connected();
    client.send('NICK', ['alice2']);
    socket.says(':alice!u@h NICK alice2');
    expect(client.chosenNick.value).toBe('alice2');
    const next = await again();
    expect(next.sent).toContain('NICK alice2');
  });

  it('is not one the server gave', async () => {
    const { client, socket, again } = await connected();
    socket.says(':alice!u@h NICK Guest4711');
    expect(client.chosenNick.value).toBeNull();
    const next = await again();
    expect(next.sent).toContain('NICK alice');
  });

  it('is the one from the login when the chosen one is taken by now', async () => {
    const { client, socket, again } = await connected();
    client.send('NICK', ['alice2']);
    socket.says(':alice!u@h NICK alice2');
    Socket.all.at(-1)!.readyState = 3;
    Socket.all.at(-1)!.onclose?.();
    await vi.advanceTimersByTimeAsync(120_000);
    const next = Socket.all.at(-1)!;
    next.onopen?.();
    next.says(':srv CAP * LS :', ':srv 433 * alice2 :Nickname is already in use');
    expect(next.sent.filter((l) => l.startsWith('NICK'))).toEqual(['NICK alice2', 'NICK alice']);
    void again;
  });
});

describe('who is away', () => {
  it('is asked for once per connection in a channel that is looked at', async () => {
    const fake = fakeChat();
    serve(fake, (msg) => (msg.command === 'WHO' ? [':srv 354 me 913 #c bob G bobacc', ':srv 354 me 913 #c ann H 0', ':srv 315 me #c :End'] : undefined));
    fake.chat.client.isupport.set('WHOX', '');
    fake.chat.client.state.value = 'connected';
    fake.feed(...welcome(), ':me!u@h JOIN #c', ':srv 353 me = #c :me bob ann', ':srv 366 me #c :End');
    fake.chat.select('#c');
    await settled();
    const c = fake.chat.find('#c')!;
    expect(c.members.value.get('bob')).toMatchObject({ away: true, account: 'bobacc' });
    expect(c.members.value.get('ann')?.away).toBeFalsy();
    fake.chat.select(fake.chat.key(fake.chat.server.name.value));
    fake.chat.select('#c');
    await settled();
    expect(fake.sent.filter((l) => l.includes('WHO #c'))).toHaveLength(1);
  });

  it('is asked for again after leaving and coming back', async () => {
    const fake = fakeChat();
    serve(fake, (msg) => (msg.command === 'WHO' ? [':srv 354 me 913 #c bob G bobacc', ':srv 315 me #c :End'] : undefined));
    fake.chat.client.isupport.set('WHOX', '');
    fake.chat.client.state.value = 'connected';
    fake.feed(...welcome());
    for (let i = 0; i < 2; i++) {
      fake.feed(':me!u@h JOIN #c', ':srv 353 me = #c :me bob', ':srv 366 me #c :End');
      fake.chat.select('#c');
      await settled();
      expect(fake.chat.find('#c')!.members.value.get('bob')?.away).toBe(true);
      fake.chat.part(fake.chat.find('#c')!);
      fake.feed(':me!u@h PART #c');
    }
  });

  it('is asked for row by row in a large channel', async () => {
    const fake = fakeChat();
    serve(fake, (msg) => (msg.command === 'USERHOST' ? [`:srv 302 me :${msg.params.map((n) => `${n}=${n === 'u3' ? '-' : '+'}u@h`).join(' ')}`] : undefined));
    fake.chat.client.state.value = 'connected';
    fake.chat.client.isupport.set('WHOX', '');
    const nicks = Array.from({ length: 600 }, (_, i) => `u${i}`);
    fake.feed(...welcome(), ':me!u@h JOIN #c', `:srv 353 me = #c :${nicks.join(' ')}`, ':srv 366 me #c :End');
    const c = fake.chat.find('#c')!;
    fake.chat.select('#c');
    fake.chat.presence.members(c, nicks.slice(0, 7));
    await settled();
    await settled();
    expect(fake.sent.some((l) => l.includes('WHO #c'))).toBe(false);
    expect(fake.sent.filter((l) => l.includes('USERHOST'))).toHaveLength(2);
    expect(c.members.value.get('u3')?.away).toBe(true);
  });
});

describe('notifications', () => {
  const shown: [string, NotificationOptions][] = [];
  const worker = (registration: unknown) => vi.stubGlobal('navigator', { serviceWorker: { getRegistration: async () => registration } });
  beforeEach(() => {
    shown.length = 0;
    vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden');
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });
  /** `new Notification` as on a phone: not allowed. */
  const forbidden = () => vi.stubGlobal('Notification', Object.assign(function () {
    throw new TypeError('Illegal constructor');
  }, { permission: 'granted' }));

  it('go through the service worker, which knows what a click opens', async () => {
    forbidden();
    worker({ active: {}, showNotification: async (title: string, options: NotificationOptions) => void shown.push([title, options]) });
    await notify({ title: 'bob', body: 'hi', tag: 'bob', target: 'bob' }, () => undefined);
    expect(shown).toEqual([['bob', expect.objectContaining({ body: 'hi', tag: 'bob', data: { target: 'bob' } })]]);
  });

  it('are shown by the page where there is no service worker', async () => {
    worker(undefined);
    const made: { onclick?: () => void; close: () => void }[] = [];
    vi.stubGlobal('Notification', Object.assign(function (this: { close: () => void }) {
      this.close = () => undefined;
      made.push(this);
    }, { permission: 'granted' }));
    const open = vi.fn();
    await notify({ title: 'bob', tag: 'bob', target: 'bob' }, open);
    made[0]?.onclick?.();
    expect(open).toHaveBeenCalledWith('bob');
  });

  it('that fail do not get in the way of the message', async () => {
    forbidden();
    worker(undefined);
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const { chat, feed } = fakeChat();
    chat.onNotify = () => {
      throw new Error('no');
    };
    feed(':srv 001 me :Welcome', ':bob!b@h PRIVMSG me :hi');
    expect(chat.find('bob')?.lines.value.at(-1)?.text).toBe('hi');
    await expect(notify({ title: 'x', tag: 'x', target: 'x' }, () => undefined)).resolves.toBeUndefined();
  });
});
