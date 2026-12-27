/** The chat shows before the server has let one in: what is done in it by
 * then waits for the welcome. */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { IrcClient, WANTED_CAPS } from '../src/irc/client';
import { parse } from '../src/irc/message';
import { Chat } from '../src/state';

/** A server that, like ferrixd, takes only registration commands before the
 * welcome and answers the others with 451. */
class Socket {
  static OPEN = 1;
  static all: Socket[] = [];
  readyState = 1;
  welcomed = false;
  sent: string[] = [];
  onopen?: () => void;
  onmessage?: (e: { data: string }) => void;
  onclose?: () => void;
  constructor() {
    Socket.all.push(this);
  }
  send(line: string) {
    this.sent.push(line);
    if (!this.welcomed && !/^(CAP|NICK|USER|AUTHENTICATE|PING|PONG) /.test(line)) this.says(':srv 451 * :You have not registered');
  }
  close() {
    this.readyState = 3;
    this.onclose?.();
  }
  says(...lines: string[]) {
    for (const data of lines) this.onmessage?.({ data });
  }
  /** Up to the middle of the SASL exchange. */
  login() {
    this.onopen?.();
    this.says(':srv CAP * LS :sasl=PLAIN batch message-tags server-time draft/chathistory draft/read-marker');
    this.says(':srv CAP * ACK :sasl batch message-tags server-time draft/chathistory draft/read-marker', 'AUTHENTICATE +');
  }
  welcome() {
    this.welcomed = true;
    this.says(':srv 900 me me!u@h me :You are now logged in', ':srv 903 me :SASL authentication successful', ':srv 001 me :Welcome', ':srv 422 me :No MOTD');
  }
  /** The lines about the conversation `name`. */
  about(name: string) {
    return this.sent.filter((l) => parse(l)?.params.includes(name));
  }
}

const HISTORY = [':srv BATCH +h chathistory zoe', '@batch=h;msgid=1;time=2026-01-01T00:00:00.000Z :zoe!u@h PRIVMSG me :hello', ':srv BATCH -h'];

describe('before the welcome', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime('2026-02-01T00:00:00Z');
    localStorage.clear();
    Socket.all = [];
    vi.stubGlobal('WebSocket', Socket);
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  function connecting() {
    const client = new IrcClient();
    const chat = new Chat(client);
    client.connect({ url: 'wss://x/irc', nick: 'me', credentials: { account: 'me', password: 'secret' } });
    return { client, chat, socket: Socket.all.at(-1)! };
  }

  it('asks for many capabilities in lines the server can read', () => {
    const { client, socket } = connecting();
    socket.onopen?.();
    const offered = WANTED_CAPS.map((c) => (c === 'sasl' ? 'sasl=PLAIN' : c));
    const half = offered.length / 2;
    socket.says(`:srv CAP * LS * :${offered.slice(0, half).join(' ')}`, `:srv CAP * LS :${offered.slice(half).join(' ')}`);
    const requests = socket.sent.filter((l) => l.startsWith('CAP REQ'));
    // With room for the names of the server and the user in the answer.
    expect(requests.length).toBeGreaterThan(1);
    for (const line of requests) expect(line.trim().length).toBeLessThanOrEqual(410);
    const asked = requests.flatMap((l) => parse(l)!.params[1]!.split(' '));
    expect(asked).toEqual(WANTED_CAPS.filter((c) => c !== 'draft/metadata-2'));
    // The login begins once all are answered, also when one is refused.
    const answer = (l: string, verb: string) => socket.says(`:srv CAP * ${verb} :${parse(l)!.params[1]}`);
    requests.slice(0, -1).forEach((l) => answer(l, 'ACK'));
    expect(socket.sent.some((l) => /^(AUTHENTICATE|CAP END)/.test(l))).toBe(false);
    answer(requests.at(-1)!, 'NAK');
    expect(socket.sent.at(-1)).toMatch(/^AUTHENTICATE /);
    expect(client.caps.has('sasl')).toBe(true);
    expect(client.caps.has(asked.at(-1)!)).toBe(false);
  });
  const asked = ['MARKREAD zoe', 'CHATHISTORY LATEST zoe * 50'];
  const read = 'MARKREAD zoe timestamp=2026-01-01T00:00:00.000Z';
  const reconnected = async () => {
    await vi.advanceTimersByTimeAsync(5000);
    const next = Socket.all.at(-1)!;
    next.login();
    next.welcome();
    return next;
  };

  it('a conversation opened during the login is loaded once it is done', () => {
    const { chat, socket } = connecting();
    socket.login();
    chat.openQuery('zoe');
    const zoe = chat.find('zoe')!;
    expect(socket.about('zoe')).toEqual([]);
    expect(zoe.loadingHistory.value).toBe(true);
    socket.welcome();
    expect(socket.about('zoe')).toEqual(asked);
    socket.says(...HISTORY);
    expect(zoe.lines.value.map((l) => l.text)).toEqual(['hello']);
    expect(zoe.loadingHistory.value).toBe(false);
    // Read once it is shown, up to what is shown.
    expect(socket.about('zoe')).toEqual([...asked, read]);
    expect(chat.toasts.value).toEqual([]);
  });

  it('one opened before the connection is even open is, too', () => {
    const { chat, socket } = connecting();
    socket.readyState = 0;
    chat.openQuery('zoe');
    socket.readyState = 1;
    socket.login();
    expect(chat.find('zoe')!.loadingHistory.value).toBe(true);
    socket.welcome();
    expect(socket.about('zoe')).toEqual(asked);
  });

  it('one opened while a lost connection comes back is, too', async () => {
    const { chat, socket } = connecting();
    socket.login();
    socket.welcome();
    socket.close();
    chat.openQuery('zoe');
    await vi.advanceTimersByTimeAsync(5000);
    const next = Socket.all.at(-1)!;
    expect(next).not.toBe(socket);
    next.login();
    expect(next.about('zoe')).toEqual([]);
    next.welcome();
    expect(next.about('zoe')).toEqual(asked);
    expect(chat.toasts.value).toEqual([]);
  });

  it('one closed again by then is not asked for', () => {
    const { chat, socket } = connecting();
    socket.login();
    chat.openQuery('zoe');
    chat.part(chat.find('zoe')!);
    socket.welcome();
    expect(socket.about('zoe')).toEqual([]);
  });

  it('one opened and left again stays unread', async () => {
    const { chat, socket } = connecting();
    socket.login();
    socket.welcome();
    socket.close();
    chat.openQuery('zoe');
    chat.select('*');
    const next = await reconnected();
    next.says(...HISTORY);
    expect(next.about('zoe')).toEqual(asked);
    expect(chat.find('zoe')!.unread.value).toBe(1);
  });

  it('what was read without a connection is told to the server', async () => {
    const { chat, socket } = connecting();
    socket.login();
    socket.welcome();
    socket.says('@msgid=1;time=2026-01-01T00:00:00.000Z :zoe!u@h PRIVMSG me :hello');
    socket.close();
    chat.openQuery('zoe');
    expect((await reconnected()).about('zoe')).toEqual([read]);
  });

  it('a long login does not count as a missing answer', async () => {
    const { chat, socket } = connecting();
    socket.login();
    chat.openQuery('zoe');
    const zoe = chat.find('zoe')!;
    await vi.advanceTimersByTimeAsync(25_000);
    expect(zoe.loadingHistory.value).toBe(true);
    socket.welcome();
    expect(socket.about('zoe')).toEqual(asked);
    // From then on it does.
    await vi.advanceTimersByTimeAsync(25_000);
    expect(zoe.historyFailed.value).toBe(true);
  });

  it('older messages cannot be loaded, and that shows at once', () => {
    const { chat, socket } = connecting();
    socket.login();
    socket.welcome();
    chat.openQuery('zoe');
    socket.says(...HISTORY);
    const zoe = chat.find('zoe')!;
    zoe.historyDone.value = false;
    socket.close();
    chat.loadOlder(zoe);
    expect(zoe.loadingHistory.value).toBe(false);
    expect(zoe.historyFailed.value).toBe(true);
  });

  it('nothing but the registration goes out', async () => {
    const { client, socket } = connecting();
    socket.login();
    const dropped = vi.fn();
    expect(client.send('PRIVMSG', ['zoe', 'hi'])).toBe(false);
    expect(await client.sendFirst('ACCOUNT', ['TOKEN', 'REVOKE'])).toBe(false);
    await client.request('WHOIS', ['zoe'], {}, { lost: dropped });
    expect(socket.sent.map((l) => l.split(' ')[0])).toEqual(['CAP', 'NICK', 'USER', 'CAP', 'AUTHENTICATE', 'AUTHENTICATE']);
    socket.welcome();
    expect(client.send('PRIVMSG', ['zoe', 'hi'])).toBe(true);
    expect(socket.sent).toContain('PRIVMSG zoe hi');
  });
});
