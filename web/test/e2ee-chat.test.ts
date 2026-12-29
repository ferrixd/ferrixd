/** Encrypted conversations in the chat: what goes out, and what never does. */

import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';

import type { Engine } from '../src/e2ee/engine';
import { FALLBACK_TEXT, MESSAGE_TAG, type Place, dmPlace, placeKey } from '../src/e2ee/wire';
import { dropDatabase, dropLater, dropSettled, finishDrops } from '../src/e2ee/drop';
import { forgetEncryption } from '../src/encryption';
import type { Message } from '../src/irc/message';
import { toBase64 } from '../src/irc/sasl';
import type { Buffer, Chat } from '../src/state';
import { openChannelSettings } from '../src/ui/channel-settings';
import { completionsAt } from '../src/ui/complete';
import { Scope } from '../src/ui/dom';
import { command, messagePane } from '../src/ui/messages';
import { encryptionNote } from '../src/ui/encryption';
import { openSearch } from '../src/ui/search';
import { stepsOf } from '../src/ui/steps';
import { Network, device } from './e2ee-network';
import { fakeChat, serve, settled } from './helpers';

const ME_BOB = dmPlace('me', 'bob');

interface Setup {
  policy?: string;
  /** The accounts of the nicks that are online. */
  online?: Record<string, string>;
  account?: string | null;
  engine?: 'broken';
  /** The modes of channels, or null: the server does not answer. */
  modes?: Record<string, string | null>;
  /** The server does not answer who somebody is. */
  silent?: boolean;
}

const chats: Chat[] = [];
const query = (chat: Chat, nick: string) => {
  chat.openQuery(nick);
  return chat.find(nick)!;
};
afterEach(() => {
  for (const chat of chats.splice(0)) chat.client.state.value = 'closed' as never;
  forgetEncryption();
  localStorage.clear();
});

async function setup(network: Network, { policy = 'optional', online = { bob: 'bob' }, account = 'me', engine, modes = {}, silent = false }: Setup = {}, own?: Engine) {
  const fake = fakeChat('me');
  const { chat, feed, sent } = fake;
  chats.push(chat);
  const raw = chat.client as unknown as { caps: Set<string> };
  raw.caps.add('ferrix.chat/e2ee').add('account-tag').add('labeled-response');
  const mine = own ?? (await device(network, 'me'));
  let closed = () => undefined as void;
  (chat.encryption as unknown as { load: unknown }).load = (_client: unknown, _name: string, options: { closed: () => void }) => ((closed = options.closed), engine === 'broken' ? Promise.reject(new Error('no storage')) : Promise.resolve({ engine: mine, directory: { ...network.directory('me'), dispose: () => undefined } }));
  let ids = 0;
  // (What a test changes while it runs counts, too.)
  const server = { modes, silent };
  const timedOut = (msg: Message): undefined => {
    (chat.client as unknown as { pendingLabels: Map<string, (m: Message[]) => void> }).pendingLabels.get(msg.tags.label ?? '')?.([]);
  };
  const modesOf = (msg: Message, channel: string) => {
    const set = server.modes[channel];
    if (set === null) return timedOut(msg);
    return [set === 'hidden' ? `:srv 403 me ${channel} :No such channel` : `:srv 324 me ${channel} ${set ?? '+nt'}`];
  };
  serve(fake, (msg: Message) => {
    const [target = '', text = ''] = msg.params;
    if (msg.command === 'MODE' && msg.params.length === 1) return modesOf(msg, target);
    if (msg.command === 'WHOIS' && server.silent) return timedOut(msg);
    if (msg.command === 'WHOIS') return [...(online[target] === undefined ? [`:srv 401 me ${target} :No such nick`] : [`:srv 311 me ${target} u h * :x`, ...(online[target] ? [`:srv 330 me ${target} ${online[target]} :is logged in as`] : [])]), `:srv 318 me ${target} :End`];
    if (msg.command === 'PRIVMSG' || msg.command === 'TAGMSG') {
      const tags = Object.entries(msg.tags).filter(([k]) => k !== 'label').map(([k, v]) => `;${k}=${v}`).join('');
      return [`@msgid=own${++ids};account=${account ?? ''}${tags} :me!u@h ${msg.command} ${target}${msg.command === 'PRIVMSG' ? ` :${text}` : ''}`];
    }
    return undefined;
  });
  feed(`:srv 005 me ferrix.chat/E2EE=${policy} :are supported`);
  chat.client.account.value = account;
  chat.client.state.value = 'connected';
  await vi.waitFor(() => expect(['ready', 'guest', 'failed', 'off', 'pending']).toContain(chat.encryption.status.value));
  /** A message by `nick`, encrypted by its engine. */
  const hear = async (from: Engine, nick: string, to: Place, text: string, target = 'me', accounts = ['me'], more = {}) => {
    const value = await from.seal({ to, text, ...more }, accounts, typeof to !== 'string');
    feed(`@msgid=${nick}${++ids};account=${nick};${MESSAGE_TAG}=${value} :${nick}!u@h PRIVMSG ${target} :${FALLBACK_TEXT}`);
    return `${nick}${ids}`;
  };
  const texts = (name: string) => chat.find(name)?.lines.value.filter((l) => l.kind === 'privmsg' || l.kind === 'action').map((l) => (l.crypt ? `${l.crypt.state}: ${l.text}` : l.text)) ?? [];
  const out = () => sent.filter((l) => /(^| )(PRIVMSG|TAGMSG|NOTICE) /.test(l));
  return { ...fake, hear, texts, out, mine, server, closed: () => closed() };
}

describe('an encrypted conversation', () => {
  test('sends only ciphertext, and shows what it says', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, out, texts } = await setup(network);
    const buffer = query(chat, 'bob');
    await chat.encryption.turn(buffer, true);
    chat.say(buffer, 'top secret');
    await vi.waitFor(() => expect(texts('bob')).toEqual(['open: top secret']));
    expect(buffer.outgoing.value).toEqual([]);
    expect(out()).toHaveLength(1);
    expect(out()[0]).toContain(`${MESSAGE_TAG}=1:`);
    expect(out()[0]).toContain(FALLBACK_TEXT);
    expect(out().join()).not.toContain('secret');
    await bob.receive();
    const value = new RegExp(`${MESSAGE_TAG.replace('+', '\\+')}=([^; ]+)`).exec(out()[0]!)![1]!;
    expect(await bob.open(value, { account: 'me', to: ME_BOB, id: 'x', time: Date.now(), nick: 'me' })).toMatchObject({ ok: true, content: { text: 'top secret' } });
  });

  test('is one as soon as the other side encrypts, and stays one', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const one = await setup(network);
    await one.hear(bob, 'bob', ME_BOB, 'psst');
    await vi.waitFor(() => expect(one.texts('bob')).toEqual(['open: psst']));
    expect(one.chat.encryption.encrypts(one.chat.find('bob')!)).toBe(true);
    // Another day, and a server that offers nothing any more.
    const two = await setup(network, { policy: 'off' }, one.mine);
    const buffer = query(two.chat, 'bob');
    expect(two.chat.encryption.encrypts(buffer)).toBe(true);
    two.chat.say(buffer, 'top secret');
    await vi.waitFor(() => expect(buffer.outgoing.value[0]?.state).toBe('failed'));
    expect(two.out()).toEqual([]);
  });

  test('also when this device cannot read it, or does not know whom it is with', async () => {
    const network = new Network();
    await device(network, 'bob');
    const older = await device(network, 'me');
    const value = await older.seal({ to: ME_BOB, text: 'from the other device' }, ['bob'], true);
    // A second device of mine: not approved.
    const { chat, feed, out } = await setup(network, { online: {} });
    expect(chat.encryption.status.value).toBe('pending');
    const buffer = query(chat, 'bob');
    feed(`@msgid=z;account=me;${MESSAGE_TAG}=${value} :me!u@h PRIVMSG bob :${FALLBACK_TEXT}`);
    await vi.waitFor(() => expect(buffer.lines.value[0]?.crypt?.state).toBe('unknown'));
    expect(chat.encryption.encrypts(buffer)).toBe(true);
    chat.say(buffer, 'top secret');
    await vi.waitFor(() => expect(buffer.outgoing.value[0]?.state).toBe('failed'));
    expect(out()).toEqual([]);
  });

  test('is one for an account that is away', async () => {
    const network = new Network();
    await device(network, 'bob');
    const { chat, out } = await setup(network, { online: {} });
    const buffer = query(chat, 'bob');
    await chat.encryption.turn(buffer, true);
    chat.say(buffer, 'later');
    await vi.waitFor(() => expect(out()).toHaveLength(1));
    // Nobody has keys under that name.
    await expect(chat.encryption.turn(query(chat, 'nobody'), true)).rejects.toThrow();
  });

  test('sends nothing when the browser cannot encrypt', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const own = await device(network, 'me');
    const { chat, hear, out } = await setup(network, { engine: 'broken' }, own);
    expect(chat.encryption.status.value).toBe('failed');
    await hear(bob, 'bob', ME_BOB, 'psst');
    const buffer = chat.find('bob')!;
    await vi.waitFor(() => expect(chat.encryption.encrypts(buffer)).toBe(true));
    chat.say(buffer, 'top secret');
    await vi.waitFor(() => expect(buffer.outgoing.value[0]?.state).toBe('failed'));
    expect(out()).toEqual([]);
  });

  test('stops when another account has the nick', async () => {
    const network = new Network();
    await device(network, 'bob');
    const mallory = await device(network, 'mallory');
    const first = await setup(network);
    await first.chat.encryption.turn(query(first.chat, 'bob'), true);
    const { chat, feed, out, texts } = await setup(network, { online: { bob: 'mallory' } }, first.mine);
    const value = await mallory.seal({ to: dmPlace('me', 'mallory'), text: 'it is me, bob' }, ['me'], true);
    feed(`@msgid=q;account=mallory;${MESSAGE_TAG}=${value} :bob!u@h PRIVMSG me :${FALLBACK_TEXT}`);
    await vi.waitFor(() => expect(texts('bob')).toEqual(['open: it is me, bob']));
    const buffer = chat.find('bob')!;
    expect(buffer.lines.value[0]?.crypt).toMatchObject({ trust: 'changed' });
    expect(chat.encryption.stranger(buffer)).toBe('mallory');
    chat.say(buffer, 'top secret');
    await vi.waitFor(() => expect(buffer.outgoing.value[0]?.state).toBe('failed'));
    expect(out()).toEqual([]);
    chat.encryption.acceptStranger(buffer);
    chat.say(buffer, 'hello mallory');
    await vi.waitFor(() => expect(out()).toHaveLength(1));
  });

  test('a new key stops it until it is accepted', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, out, mine } = await setup(network);
    const buffer = query(chat, 'bob');
    await chat.encryption.turn(buffer, true);
    chat.say(buffer, 'one');
    await vi.waitFor(() => expect(out()).toHaveLength(1));
    await bob.reset();
    chat.say(buffer, 'two');
    await vi.waitFor(() => expect(buffer.outgoing.value.at(-1)?.state).toBe('failed'));
    expect(out()).toHaveLength(1);
    await mine.trust('bob', (await mine.safetyNumber('bob'))!.key, true);
    chat.retry(buffer, buffer.outgoing.value.at(-1)!.id);
    await vi.waitFor(() => expect(out()).toHaveLength(2));
    expect(out()[1]).toContain(`${MESSAGE_TAG}=1:`);
  });

  test('reactions are encrypted, and read', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, feed, hear, out, texts } = await setup(network);
    const id = await hear(bob, 'bob', ME_BOB, 'psst');
    await vi.waitFor(() => expect(texts('bob')).toEqual(['open: psst']));
    const buffer = chat.find('bob')!;
    const reactions = () => buffer.lines.value.find((l) => l.msgid === id)?.reactions;
    chat.react(buffer, id, '👍');
    await vi.waitFor(() => expect(Object.keys(reactions() ?? {})).toEqual(['👍']));
    expect(out()).toHaveLength(1);
    expect(out().join()).not.toMatch(/👍|\+draft\/re/);
    const value = await bob.seal({ to: ME_BOB, reply: id, react: '🎉' }, ['me'], true);
    feed(`@msgid=r;account=bob;${MESSAGE_TAG}=${value} :bob!u@h TAGMSG me`);
    await vi.waitFor(() => expect(Object.keys(reactions() ?? {}).sort()).toEqual(['🎉', '👍'].sort()));
  });

  test('a long text goes out in parts that are all encrypted', async () => {
    const network = new Network();
    await device(network, 'bob');
    const { chat, out, texts } = await setup(network);
    const buffer = query(chat, 'bob');
    await chat.encryption.turn(buffer, true);
    const text = `start ${'word '.repeat(1200)}end`;
    chat.say(buffer, text);
    await vi.waitFor(() => expect(buffer.outgoing.value).toEqual([]));
    expect(out().length).toBeGreaterThan(1);
    expect(out().every((l) => l.includes(`${MESSAGE_TAG}=1:`) && !l.includes('word'))).toBe(true);
    // (Each is shown once it is decrypted, and that is after its echo.)
    await vi.waitFor(() => expect(texts('bob')).toHaveLength(out().length));
    const shown = texts('bob').map((part) => part.replace(/^open: /, ''));
    expect(shown.join('').replaceAll(' ', '')).toBe(text.replaceAll(' ', ''));
  });
});

test('without encryption everything is as before', async () => {
  const network = new Network();
  for (const how of [{ policy: 'off' }, { account: null }, {}] satisfies Setup[]) {
    const { chat, out, texts } = await setup(network, { online: { bob: '' }, ...how });
    const buffer = query(chat, 'bob');
    expect(chat.encryption.encrypts(buffer)).toBe(false);
    chat.say(buffer, 'hello');
    await vi.waitFor(() => expect(texts('bob')).toEqual(['hello']));
    expect(out()[0]).toContain('hello');
    expect(out()[0]).not.toContain(MESSAGE_TAG);
  }
});

test('a guest sends nothing where encryption is required', async () => {
  const { chat, out } = await setup(new Network(), { policy: 'required', account: null });
  const buffer = query(chat, 'bob');
  chat.say(buffer, 'top secret');
  await vi.waitFor(() => expect(buffer.outgoing.value[0]?.state).toBe('failed'));
  expect(out()).toEqual([]);
});

describe('what is encrypted stays so', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  test('when the browser stores nothing', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, hear, texts } = await setup(network);
    const full = () => {
      throw new Error('full');
    };
    vi.stubGlobal('localStorage', { getItem: () => null, setItem: full, removeItem: full, clear: full });
    await hear(bob, 'bob', ME_BOB, 'psst');
    await vi.waitFor(() => expect(texts('bob')).toEqual(['open: psst']));
    expect(chat.encryption.encrypts(chat.find('bob')!)).toBe(true);
  });

  test('when another tab logs out', async () => {
    const network = new Network();
    await device(network, 'bob');
    const { chat, out, closed } = await setup(network);
    const buffer = query(chat, 'bob');
    await chat.encryption.turn(buffer, true);
    forgetEncryption();
    closed();
    expect(chat.encryption.status.value).toBe('closed');
    chat.say(buffer, 'top secret');
    await vi.waitFor(() => expect(buffer.outgoing.value[0]?.state).toBe('failed'));
    expect(out()).toEqual([]);
    // Not even a new connection makes new keys here.
    chat.client.state.value = 'closed' as never;
    chat.client.state.value = 'connected';
    await settled();
    expect(chat.encryption.engine).toBeNull();
    expect(chat.encryption.status.value).toBe('closed');
  });

  test('for a command of a bot, which could not read it', async () => {
    const network = new Network();
    await device(network, 'bob');
    const { chat, feed, out } = await setup(network, { online: { bob: 'bob', helper: '' } });
    const raw = chat.client as unknown as { caps: Set<string> };
    raw.caps.add('draft/bot-cmds').add('echo-message').add('message-tags').add('batch');
    for (const name of ['#room', '#open']) feed(`:me!u@h JOIN ${name}`, `:srv 353 me = ${name} :me helper`, `:srv 366 me ${name} :End`);
    const list = toBase64(JSON.stringify({ commands: ['weather', 'whisper', 'talk'].map((name, i) => ({ name, contexts: [['public'], ['private'], ['pm']][i], options: [{ name: 'city', type: 'string' }] })) }));
    feed(`@bot;+draft/bot-cmds=${list} :helper!b@h TAGMSG me`);
    const [room, open] = [chat.find('#room')!, chat.find('#open')!];
    for (const buffer of [room, open]) await chat.encryption.decided(buffer);
    const offered = (buffer: Buffer, typed: string) => completionsAt(chat, buffer, typed, typed.length)?.items.length ?? 0;
    // Turned on by the user, or demanded by the channel.
    await chat.encryption.turn(room, true);
    feed(':srv MODE #open +E');
    for (const buffer of [room, open]) {
      expect(offered(buffer, '/weath')).toBe(0);
      chat.bots.want(chat.placeOf(buffer));
      // (To the bot alone is as readable for the server.)
      for (const line of ['weather Berlin', 'weather@helper Berlin', 'whisper Berlin']) expect(() => command(chat, buffer, line), line).toThrow('encrypted');
      expect(() => command(chat, buffer, 'nothing Berlin')).toThrow('/nothing');
    }
    expect(out()).toEqual([]);
    feed(':srv MODE #open -E');
    expect(offered(open, '/weath')).toBe(1);
    command(chat, open, 'weather Berlin');
    expect(out()).toHaveLength(1);
    expect(out()[0]).toContain('+draft/bot-cmd=');
    // In a direct conversation it may not be known yet.
    const talk = query(chat, 'helper');
    expect(chat.encryption.decide(talk)).toBe('ask');
    expect(() => command(chat, talk, 'talk Berlin')).toThrow('not known yet');
    await vi.waitFor(() => expect(chat.encryption.decide(talk)).toBe('plain'));
    command(chat, talk, 'talk Berlin');
    expect(out()).toHaveLength(2);
  });

  test('in a channel that wants it, from the first message on', async () => {
    const network = new Network();
    const { chat, feed, out, server } = await setup(network, { modes: { '#secret': '+Ent', '#open': '+nt', '#mute': null } });
    for (const name of ['#secret', '#open', '#mute']) feed(`:me!u@h JOIN ${name}`, `:srv 353 me = ${name} :@me`, `:srv 366 me ${name} :End`);
    const [secret, open, mute] = ['#secret', '#open', '#mute'].map((name) => chat.find(name)!) as [Buffer, Buffer, Buffer];
    // Neither is a reaction, a raw line or a command before that is known.
    expect(() => command(chat, secret, 'raw PRIVMSG #secret :top secret')).toThrow('not known yet');
    chat.react(secret, 'x', '👍');
    for (const buffer of [secret, open, mute]) chat.say(buffer, 'hello');
    await vi.waitFor(() => expect(out()).toHaveLength(3));
    expect(out().filter((l) => l.includes('#open')).join()).toMatch(/ hello$/);
    for (const line of out().filter((l) => l.includes('#secret'))) expect(line).toContain(`${MESSAGE_TAG}=1:`);
    expect(out().join()).not.toMatch(/top secret|👍/);
    // No answer: it stays, and can be sent again.
    await vi.waitFor(() => expect(mute.outgoing.value[0]?.state).toBe('failed'));
    expect(out().join()).not.toContain('#mute');
    server.modes['#mute'] = '+nt';
    chat.retry(mute, mute.outgoing.value[0]!.id);
    await vi.waitFor(() => expect(out()).toHaveLength(4));
    // Who comes back asks anew.
    server.modes['#open'] = '+Ent';
    feed(':me!u@h PART #open', ':me!u@h JOIN #open');
    chat.say(open, 'top secret');
    await vi.waitFor(() => expect(out()).toHaveLength(5));
    expect(out()[4]).toContain(`${MESSAGE_TAG}=1:`);
  });

  test('but without a connection, the text is given back as always', async () => {
    const network = new Network();
    const { chat, feed, out, sent, server } = await setup(network, { modes: { '#open': '+nt' } });
    feed(':me!u@h JOIN #open', ':srv 353 me = #open :@me', ':srv 366 me #open :End');
    const open = chat.find('#open')!;
    await chat.encryption.decided(open);
    const client = chat.client as unknown as { ws: { readyState: number } | null; closeListeners: Set<() => void> };
    const socket = client.ws;
    client.ws = null;
    chat.client.state.value = 'connecting';
    for (const fn of client.closeListeners) fn();
    const unsent = vi.fn();
    chat.say(open, 'hello', undefined, {}, unsent);
    await vi.waitFor(() => expect(unsent).toHaveBeenCalledOnce());
    expect(open.outgoing.value).toEqual([]);
    chat.say(open, 'again', undefined, {}, () => false);
    await vi.waitFor(() => expect(open.outgoing.value).toMatchObject([{ text: 'again', state: 'failed', reason: 'Not sent: the connection to the server is gone.' }]));
    expect(out()).toEqual([]);

    // Nor is the server asked about channels one is not in.
    client.ws = socket;
    chat.client.state.value = 'connected';
    server.modes['#open'] = null;
    feed(':op!u@h KICK #open me');
    sent.length = 0;
    chat.select(open.name.value);
    await new Promise((resolve) => setTimeout(resolve));
    expect(sent.filter((l) => l.includes('MODE'))).toEqual([]);
    // Nothing is hidden from who writes there from outside: the server is the
    // one to refuse that.
    server.modes['#open'] = 'hidden';
    chat.toasts.value = [];
    chat.say(open, 'from outside');
    await vi.waitFor(() => expect(out()).toEqual([expect.stringMatching(/PRIVMSG #open :from outside$/)]));
    expect(chat.toasts.value).toEqual([]);
  });

  test('in a channel that wanted it only after one had left', async () => {
    const network = new Network();
    const { chat, feed, out, server } = await setup(network, { modes: { '#room': '+t' } });
    feed(':me!u@h JOIN #room', ':srv 353 me = #room :@me', ':srv 366 me #room :End');
    const room = chat.find('#room')!;
    await chat.encryption.decided(room);
    feed(':op!u@h KICK #room me');
    server.modes['#room'] = '+Et';
    chat.say(room, 'top secret');
    await vi.waitFor(() => expect(chat.encryption.encrypts(room)).toBe(true));
    await chat.encryption.idle();
    expect(out().join()).not.toContain('top secret');
    // What one learns from outside does not hold for long either.
    feed(':me!u@h JOIN #hall', ':me!u@h PART #hall');
    const hall = chat.find('#hall')!;
    await chat.encryption.decided(hall);
    expect(chat.encryption.decide(hall)).toBe('plain');
    vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 60_000);
    expect(chat.encryption.decide(hall)).toBe('ask');
    vi.restoreAllMocks();
  });

  test('what is written right before one leaves goes out first', async () => {
    const network = new Network();
    const { chat, feed, sent } = await setup(network, { modes: { '#open': '+nt', '#secret': '+Ent', '#mute': null } });
    feed(...['#open', '#secret', '#mute'].map((name) => `:me!u@h JOIN ${name}`));
    chat.toasts.value = [];
    for (const name of ['#open', '#secret', '#mute']) {
      const buffer = chat.find(name)!;
      chat.say(buffer, 'sorry, wrong channel');
      chat.part(buffer);
      chat.part(buffer);
      await vi.waitFor(() => expect(chat.find(name)).toBeUndefined());
      const lines = sent.filter((l) => l.includes(name) && /PART|PRIVMSG/.test(l)).map((l) => /PART|PRIVMSG/.exec(l)![0]);
      expect(lines, name).toEqual(name === '#mute' ? ['PART'] : ['PRIVMSG', 'PART']);
    }
    expect(chat.toasts.value.map((toast) => toast.text)).toEqual([expect.stringContaining('did not say')]);
    expect(sent.filter((l) => l.includes('PRIVMSG #secret')).join()).not.toContain('sorry');
  });

  test('nor is a message lost that was written before the conversation was closed', async () => {
    const network = new Network();
    const { chat, out } = await setup(network, { silent: true });
    chat.toasts.value = [];
    chat.say(query(chat, 'bob'), 'hello');
    chat.part(chat.find('bob')!);
    // It closes at once, and what bob writes then opens it anew.
    expect(chat.find('bob')).toBeUndefined();
    await vi.waitFor(() => expect(chat.toasts.value.map((toast) => toast.text)).toEqual([expect.stringContaining('did not say')]));
    expect(out()).toEqual([]);
  });

  test('what was written as an encrypted message is not sent as another one later', async () => {
    const network = new Network();
    const { chat, feed, out } = await setup(network);
    feed(':me!u@h JOIN #room', '@msgid=x :bob!u@h PRIVMSG #room :hello');
    const room = chat.find('#room')!;
    await chat.encryption.decided(room);
    let read = (): void => undefined;
    void chat.encryption.whileReading(room, new Promise<void>((resolve) => (read = resolve)));
    chat.say(room, 'open');
    await chat.encryption.turn(room, true);
    chat.say(room, 'top secret');
    chat.react(room, 'x', '👍');
    await chat.encryption.turn(room, false);
    read();
    await vi.waitFor(() => expect(out()).toHaveLength(3));
    expect(out()[0]).toMatch(/PRIVMSG #room :?open$/);
    for (const line of out().slice(1)) expect(line).toContain(`${MESSAGE_TAG}=1:`);
  });

  test('one that cannot be sent at all does not hold up the others, or the channel', async () => {
    const network = new Network();
    const { chat, feed, out } = await setup(network);
    feed(':me!u@h JOIN #room');
    const room = chat.find('#room')!;
    chat.say(room, 'a\0b');
    chat.say(room, 'fine');
    await vi.waitFor(() => expect(out()).toEqual([expect.stringMatching(/PRIVMSG #room :?fine$/)]));
    expect(room.outgoing.value.filter((o) => o.state === 'failed').map((o) => o.text)).toEqual(['a\0b']);
    chat.part(room);
    await vi.waitFor(() => expect(chat.find('#room')).toBeUndefined());
  });

  test('a question that got lost with the connection is asked again', async () => {
    const network = new Network();
    const { chat, out, server } = await setup(network, { silent: true });
    const client = chat.client as unknown as { closeListeners: Set<() => void> };
    const request = chat.client.request.bind(chat.client);
    vi.spyOn(chat.client, 'request').mockImplementationOnce(async () => {
      await Promise.resolve();
      for (const fn of client.closeListeners) fn();
      server.silent = false;
      return [];
    }).mockImplementation(request);
    const bob = query(chat, 'bob');
    chat.say(bob, 'hello');
    await vi.waitFor(() => expect(out()).toHaveLength(1));
    expect(bob.outgoing.value.some((o) => o.state === 'failed')).toBe(false);
  });

  test('what waits goes out in its order, reactions too, and before one leaves', async () => {
    const network = new Network();
    const { chat, feed, sent } = await setup(network);
    feed(':me!u@h JOIN #room', '@msgid=x :bob!u@h PRIVMSG #room :hello');
    const room = chat.find('#room')!;
    chat.say(room, 'first');
    // Encrypted history arrives, which turns out not to matter.
    let read = (): void => undefined;
    void chat.encryption.whileReading(room, new Promise<void>((resolve) => (read = resolve)));
    chat.say(room, 'second');
    chat.react(room, 'x', '👍');
    chat.say(room, 'third');
    chat.part(room);
    setTimeout(() => read(), 20);
    await vi.waitFor(() => expect(chat.find('#room')).toBeUndefined());
    const lines = sent.filter((l) => /PRIVMSG|TAGMSG|PART/.test(l)).map((l) => /first|second|third|TAGMSG|PART/.exec(l)?.[0]);
    expect(lines).toEqual(['first', 'second', 'TAGMSG', 'third', 'PART']);
  });

  test('who comes back or writes before a channel is left stays there', async () => {
    const network = new Network();
    const { chat, feed, sent } = await setup(network);
    const names = ['#join', '#write', '#open'];
    feed(...names.map((name) => `:me!u@h JOIN ${name}`));
    for (const name of names) {
      const buffer = chat.find(name)!;
      chat.say(buffer, 'one');
      chat.part(buffer);
      if (name === '#join') chat.join(name);
      else if (name === '#open') chat.select(name);
      else chat.say(buffer, 'two');
    }
    await vi.waitFor(() => expect(sent.filter((l) => l.includes('PRIVMSG'))).toHaveLength(4));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(sent.filter((l) => l.includes('PART'))).toEqual([]);
    expect(names.every((name) => chat.find(name))).toBe(true);
  });

  test('nor does anything go out readable once a channel is closed', async () => {
    const network = new Network();
    const { chat, feed, out } = await setup(network, { modes: { '#secret': 'hidden' } });
    feed(':me!u@h JOIN #secret');
    const secret = chat.find('#secret')!;
    chat.toasts.value = [];
    chat.say(secret, 'top secret');
    feed(':op!u@h KICK #secret me');
    chat.part(secret);
    expect(chat.find('#secret')).toBeUndefined();
    await vi.waitFor(() => expect(chat.toasts.value.at(-1)?.text).toContain('did not say'));
    expect(out()).toEqual([]);
  });

  test('who was not let in again after a new connection is told why', async () => {
    const network = new Network();
    const { chat, feed, out, sent } = await setup(network, { modes: { '#ops': 'hidden' } });
    (chat.client as unknown as { caps: Set<string> }).caps.add('soju.im/search');
    feed(':me!u@h JOIN #ops', ':srv 474 me #ops :Cannot join channel (+b)');
    const ops = chat.find('#ops')!;
    // (It is for the server to refuse.)
    chat.say(ops, 'hello');
    await vi.waitFor(() => expect(out()).toEqual([expect.stringMatching(/PRIVMSG #ops :?hello$/)]));
    expect(await chat.encryption.maybeSecrets()).toBe(false);
    // That does not hold for long.
    vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 60_000);
    expect(chat.encryption.decide(ops)).toBe('ask');
    vi.restoreAllMocks();
    expect(sent.filter((l) => l.includes('MODE #ops'))).toHaveLength(1);
  });

  test('an answer about the old name of a channel does not count', async () => {
    const network = new Network();
    const { chat, feed, out } = await setup(network, { modes: { '#old': 'hidden', '#new': '+Ent' } });
    feed(':me!u@h JOIN #old');
    const room = chat.find('#old')!;
    chat.say(room, 'top secret');
    feed(':op!u@h RENAME #old #new :better');
    await vi.waitFor(() => expect(chat.encryption.encrypts(room)).toBe(true));
    await chat.encryption.idle();
    expect(out().join()).not.toContain('top secret');
  });

  test('who was looked up without encryption is looked up again with it', async () => {
    const network = new Network();
    await device(network, 'carol');
    const { chat, feed, out } = await setup(network);
    const memory = chat.encryption as unknown as { memory(): { places: Record<string, true> }; remember(m: unknown): void };
    memory.remember({ ...memory.memory(), places: { [placeKey(dmPlace('me', 'alice'))]: true } });
    const carol = query(chat, 'carol');
    feed(':srv 005 me ferrix.chat/E2EE=off :are supported');
    chat.say(carol, 'open');
    await vi.waitFor(() => expect(out()).toHaveLength(1));
    feed(':srv 005 me ferrix.chat/E2EE=optional :are supported');
    await vi.waitFor(() => expect(chat.encryption.available(carol)).toBe(true));
    expect(chat.encryption.decide(carol)).toBe('ask');
    await chat.encryption.decided(carol);
    expect(chat.encryption.peerOf(carol)).toBe('carol');
  });

  test('an engine that has not started yet does not mean that somebody has no keys', async () => {
    const network = new Network();
    await device(network, 'carol');
    const { chat, out } = await setup(network);
    (chat.encryption as unknown as { running: () => Promise<null> }).running = () => Promise.resolve(null);
    const carol = query(chat, 'carol');
    chat.say(carol, 'hello');
    await vi.waitFor(() => expect(carol.outgoing.value[0]?.state).toBe('failed'));
    expect(out()).toEqual([]);
  });

  test('the echo of the last message does not open a channel again', async () => {
    const network = new Network();
    const { chat, feed } = await setup(network);
    feed(':me!u@h JOIN #open');
    chat.part(chat.find('#open')!);
    feed('@msgid=late;account=me :me!u@h PRIVMSG #open :bye all', ':bob!u@h PRIVMSG #open :bye', '@+typing=active :bob!u@h TAGMSG #open');
    expect(chat.find('#open')).toBeUndefined();
    feed(':me!u@h PART #open', ':me!u@h JOIN #open', ':bob!u@h PRIVMSG #open :back?');
    expect(chat.find('#open')!.lines.value.map((l) => l.text)).toContain('back?');
    // Also if it is joined again before that is confirmed.
    chat.part(chat.find('#open')!);
    feed(':me!u@h JOIN #open', ':bob!u@h PRIVMSG #open :again?');
    expect(chat.find('#open')!.lines.value.map((l) => l.text)).toContain('again?');
  });

  test('/msg to an encrypted channel, or to a part of it, is not readable', async () => {
    const network = new Network();
    const { chat, feed, out } = await setup(network, { modes: { '#secret': '+Ent', '#open': '+nt' } });
    feed(':srv 005 me STATUSMSG=@+ :are supported', ':me!u@h JOIN #secret', ':me!u@h JOIN #open');
    chat.say(chat.buffer('@#open', 'query'), 'for the ops');
    await vi.waitFor(() => expect(out()).toEqual([expect.stringMatching(/PRIVMSG @#open :?for the ops$/)]));
    const ops = chat.buffer('@#secret', 'query');
    chat.say(ops, 'the password is x');
    await vi.waitFor(() => expect(ops.outgoing.value[0]?.state).toBe('failed'));
    expect(ops.outgoing.value[0]!.reason).toContain('#secret');
    expect(chat.buffer('#other', 'query').kind).toBe('channel');
    expect(out().join()).not.toContain('password');
  });

  test('leaving does not wait for ever', async () => {
    const network = new Network();
    const { chat, feed, out } = await setup(network);
    feed(':me!u@h JOIN #slow');
    const slow = chat.find('#slow')!;
    let answer = (): void => undefined;
    void chat.encryption.whileReading(slow, new Promise<void>((resolve) => (answer = resolve)));
    chat.toasts.value = [];
    vi.useFakeTimers();
    chat.say(slow, 'hello');
    chat.part(slow);
    await vi.advanceTimersByTimeAsync(4_900);
    expect(chat.find('#slow')).toBe(slow);
    await vi.advanceTimersByTimeAsync(200);
    vi.useRealTimers();
    expect(chat.find('#slow')).toBeUndefined();
    expect(chat.toasts.value).toHaveLength(1);
    // Nor does it go out after that.
    answer();
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(out()).toEqual([]);
  });

  test('what is found out counts only if nothing new is being read', async () => {
    const network = new Network();
    const { chat, feed } = await setup(network);
    feed(':me!u@h JOIN #room');
    const room = chat.find('#room')!;
    // While the server is asked for the modes, encrypted history arrives.
    const maybe = chat.encryption.maybeSecrets(room);
    let read = (): void => undefined;
    void chat.encryption.whileReading(room, new Promise<void>((resolve) => (read = resolve)));
    setTimeout(() => {
      chat.encryption.noticed(room, { nick: 'bob', account: 'bob', time: Date.now() });
      read();
    }, 30);
    expect(await maybe).toBe(true);
  });

  test('a server without encryption is not asked for keys', async () => {
    const network = new Network();
    await device(network, 'alice');
    const { chat, feed, out } = await setup(network);
    await chat.encryption.turn(query(chat, 'alice'), true).catch(() => undefined);
    const memory = chat.encryption as unknown as { memory(): { places: Record<string, true> }; remember(m: unknown): void; loaded: { directory: { devices: unknown } } | null };
    memory.remember({ ...memory.memory(), places: { [placeKey(dmPlace('me', 'alice'))]: true } });
    const devices = vi.fn(() => Promise.reject(new Error('TIMEOUT')));
    memory.loaded!.directory.devices = devices;
    feed(':srv 005 me ferrix.chat/E2EE=off :are supported');
    expect(chat.encryption.policy.value).toBe('off');
    chat.say(query(chat, 'carol'), 'hello');
    await vi.waitFor(() => expect(out()).toEqual([expect.stringMatching(/PRIVMSG carol :?hello$/)]));
    expect(devices).not.toHaveBeenCalled();
  });

  test('a second click while that is found out does not take the reaction back', async () => {
    const network = new Network();
    const { chat, feed, out } = await setup(network, {});
    feed(':me!u@h JOIN #open', '@msgid=x :bob!u@h PRIVMSG #open :hello');
    const open = chat.find('#open')!;
    expect(chat.encryption.decide(open)).toBe('ask');
    chat.react(open, 'x', '👍');
    chat.react(open, 'x', '👍');
    await vi.waitFor(() => expect(out()).toHaveLength(1));
    await new Promise((resolve) => setTimeout(resolve));
    expect(out()).toEqual([expect.stringContaining('+draft/react=👍')]);
  });

  test('when the server does not say who somebody is', async () => {
    const network = new Network();
    await device(network, 'alice2');
    const { chat, feed, out, server } = await setup(network, { online: { alice: 'alice2' }, silent: true });
    // On another device, the conversation with that account is encrypted.
    const memory = (chat.encryption as unknown as { memory(): { places: Record<string, true> }; remember(m: unknown): void });
    memory.remember({ ...memory.memory(), places: { [placeKey(dmPlace('me', 'alice2'))]: true } });
    const buffer = query(chat, 'alice');
    feed('@msgid=old :alice!u@h PRIVMSG me :before she had an account');
    chat.say(buffer, 'top secret');
    chat.react(buffer, 'old', '👍');
    await vi.waitFor(() => expect(buffer.outgoing.value[0]?.state).toBe('failed'));
    expect(chat.encryption.decide(buffer)).toBe('ask');
    expect(out()).toEqual([]);
    server.silent = false;
    chat.react(buffer, 'old', '👍');
    chat.retry(buffer, buffer.outgoing.value[0]!.id);
    await vi.waitFor(() => expect(out()).toHaveLength(2));
    for (const line of out()) expect(line).toContain(`${MESSAGE_TAG}=1:`);
    // Also in a browser that cannot encrypt.
    chat.encryption.status.value = 'failed';
    feed(':srv 005 me x :are supported');
    const other = query(chat, 'bob');
    expect(chat.encryption.decide(other)).toBe('ask');
  });

  test('for what is told to a bot at work', async () => {
    const network = new Network();
    const { chat, feed, out } = await setup(network);
    feed(':me!u@h JOIN #room', ':srv 353 me = #room :@me helper', ':srv 366 me #room :End', '@msgid=q1;account=me :me!u@h PRIVMSG #room :helper: do it');
    const room = chat.find('#room')!;
    await chat.encryption.decided(room);
    const flow = { msg: 'workflow', id: 'w1', state: 'start', name: 'Research', trigger: 'q1', features: ['interactive'] };
    feed(`@bot;+draft/bot-tools=${toBase64(JSON.stringify(flow))} :helper!b@h TAGMSG #room`);
    const el = stepsOf(new Scope(), chat, room, room.lines.value.find((l) => l.msgid === 'q1')!);
    const field = el.querySelector<HTMLInputElement>('.steps-input input')!;
    const tell = () => {
      field.value = 'top secret';
      el.querySelector('.steps-input')!.dispatchEvent(new Event('submit', { cancelable: true }));
    };
    await chat.encryption.turn(room, true);
    tell();
    expect(out()).toEqual([]);
    expect(field.value).toBe('top secret');
    await chat.encryption.turn(room, false);
    tell();
    expect(out()).toHaveLength(1);
    expect(field.value).toBe('');
  });

  test('for /raw, however the target is written', async () => {
    const network = new Network();
    await device(network, 'bob');
    const { chat, feed, out } = await setup(network);
    chat.client.isupport.set('STATUSMSG', '@+');
    feed(':me!u@h JOIN #room');
    const room = chat.find('#room')!;
    await chat.encryption.turn(room, true);
    await chat.encryption.turn(query(chat, 'bob'), true);
    chat.part(chat.find('bob')!);
    expect(chat.find('bob')).toBeUndefined();
    for (const line of ['PRIVMSG #room :x', 'PRIVMSG @#room :x', 'notice #other,+#room :x', '@+a=b PRIVMSG #room :x', 'PRIVMSG  #room :x', 'PRIVMSG bob :x']) {
      expect(() => command(chat, room, `raw ${line}`), line).toThrow();
    }
    expect(out()).toEqual([]);
    command(chat, room, 'raw PRIVMSG #other :x');
    expect(out()).toHaveLength(1);
  });
});

test('a message deleted before it was decrypted is not kept', async () => {
  const network = new Network();
  const bob = await device(network, 'bob');
  const { chat, feed, mine } = await setup(network);
  const value = await bob.seal({ to: ME_BOB, text: 'never mind' }, ['me'], true);
  feed(`@msgid=gone;account=bob;${MESSAGE_TAG}=${value} :bob!u@h PRIVMSG me :${FALLBACK_TEXT}`, ':bob!u@h REDACT me gone');
  await chat.encryption.idle();
  await vi.waitFor(() => expect(chat.find('bob')?.lines.value[0]?.redacted).toBe(true));
  await chat.encryption.idle();
  expect(await mine.search(['mind'], {}, 10)).toEqual([]);
});

test('a reply shows what it answers once that is decrypted', async () => {
  const network = new Network();
  const bob = await device(network, 'bob');
  const { chat, feed, mine } = await setup(network);
  const value = await bob.seal({ to: ME_BOB, text: 'the parent' }, ['me'], true);
  const buffer = query(chat, 'bob');
  const scope = new Scope();
  const pane = messagePane(scope, { chat, showEvents: () => true, markdown: () => false, canUpload: () => false, uploadTarget: () => null }, buffer);
  // The keys come after the messages.
  const receive = vi.spyOn(mine, 'receive').mockResolvedValue();
  feed(`@msgid=p;account=bob;${MESSAGE_TAG}=${value} :bob!u@h PRIVMSG me :${FALLBACK_TEXT}`);
  await vi.waitFor(() => expect(buffer.lines.value[0]?.crypt?.state).toBe('unknown'));
  feed('@msgid=r;account=bob;+draft/reply=p :bob!u@h PRIVMSG me :the reply');
  await vi.waitFor(() => expect(pane.querySelector('.quote-text')?.textContent).toBeTruthy());
  expect(pane.querySelector('.quote-text')?.textContent).not.toContain('the parent');
  receive.mockRestore();
  await mine.receive();
  chat.unlock(null);
  await vi.waitFor(() => expect(pane.querySelector('.quote-text')?.textContent).toContain('the parent'));
  scope.dispose();
});

test('a server cannot put a link preview under an encrypted message', async () => {
  const network = new Network();
  const bob = await device(network, 'bob');
  const { chat, feed, hear, texts } = await setup(network);
  const buffer = query(chat, 'bob');
  const scope = new Scope();
  const pane = messagePane(scope, { chat, showEvents: () => true, markdown: () => false, canUpload: () => false, uploadTarget: () => null }, buffer);
  const secret = await hear(bob, 'bob', ME_BOB, 'see https://bank.test/');
  await vi.waitFor(() => expect(texts('bob')).toEqual(['open: see https://bank.test/']));
  feed('@msgid=plain;account=bob :bob!u@h PRIVMSG me :https://site.test/');
  for (const id of [secret, 'plain']) buffer.setPreview(id, { title: `About ${id}`, snippet: '', image: '' });
  expect(buffer.lines.value.map((l) => l.preview?.title)).toEqual([`About ${secret}`, 'About plain']);
  // The readable one has its preview: both were drawn.
  await vi.waitFor(() => expect(pane.querySelector('.link-preview')).toBeTruthy());
  expect([...pane.querySelectorAll('.link-preview')].map((card) => card.textContent)).toEqual(['About plain']);
  scope.dispose();
});

test('the server is asked for encrypted words only when the user says so', async () => {
  const network = new Network();
  const bob = await device(network, 'bob');
  const { chat, hear, sent, texts } = await setup(network);
  (chat.client as unknown as { caps: Set<string> }).caps.add('soju.im/search');
  await hear(bob, 'bob', ME_BOB, 'the treasure map');
  await vi.waitFor(() => expect(texts('bob')).toEqual(['open: the treasure map']));
  const asked = () => sent.filter((l) => l.includes('SEARCH '));
  const scope = new Scope();
  const found = () => document.querySelectorAll('.search-results .result').length;
  // In the conversation, everywhere, and in it after it was closed.
  openSearch(chat, chat.find('bob')!, scope, 'treasure');
  await vi.waitFor(() => expect(found()).toBe(1));
  document.querySelector<HTMLDialogElement>('dialog')!.remove();
  chat.part(chat.find('bob')!);
  for (const words of ['treasure', 'treasure in:bob']) {
    openSearch(chat, chat.server, scope, words);
    await vi.waitFor(() => expect(found()).toBe(1));
    if (words === 'treasure') document.querySelector<HTMLDialogElement>('dialog')!.remove();
  }
  expect(asked()).toEqual([]);
  [...document.querySelectorAll('button')].find((b) => b.textContent === 'Search on the server, too')!.click();
  await vi.waitFor(() => expect(asked()).toHaveLength(1));
  scope.dispose();
  document.body.replaceChildren();
});

test('nor for what was encrypted before it was turned off', async () => {
  const network = new Network();
  const bob = await device(network, 'bob');
  const { chat, feed, hear, sent, texts } = await setup(network);
  (chat.client as unknown as { caps: Set<string> }).caps.add('soju.im/search');
  const { encryption } = chat;
  expect(encryption.secrets()).toBe(false);
  await hear(bob, 'bob', ME_BOB, 'the treasure map');
  await vi.waitFor(() => expect(texts('bob')).toEqual(['open: the treasure map']));
  const buffer = chat.find('bob')!;
  await encryption.turn(buffer, false);
  expect(encryption.encrypts(buffer)).toBe(false);
  const scope = new Scope();
  for (const from of [buffer, chat.server]) {
    openSearch(chat, from, scope, 'treasure');
    await vi.waitFor(() => expect(document.querySelectorAll('.search-results .result')).toHaveLength(1));
    document.querySelector<HTMLDialogElement>('dialog')!.remove();
  }
  expect(sent.filter((l) => l.includes('SEARCH '))).toEqual([]);
  // One that never was is searched on the server.
  feed(':me!u@h JOIN #open');
  openSearch(chat, chat.find('#open')!, scope, 'treasure in:#open');
  await vi.waitFor(() => expect(sent.filter((l) => l.includes('SEARCH '))).toHaveLength(1));
  scope.dispose();
  document.body.replaceChildren();
});

test('nor before it is known whether a channel demands encryption', async () => {
  const network = new Network();
  const { chat, feed, sent, server } = await setup(network, { modes: { '#secret': '+Ent', '#mute': null } });
  (chat.client as unknown as { caps: Set<string> }).caps.add('soju.im/search');
  feed(':me!u@h JOIN #secret', ':me!u@h JOIN #mute');
  const scope = new Scope();
  const spared = () => [...document.querySelectorAll('.search p')].some((p) => !(p as HTMLElement).hidden && p.textContent!.includes('Searched in this browser only'));
  // One of them is, or the server does not say.
  for (const words of ['salary in:#secret', 'salary in:#mute', 'salary']) {
    openSearch(chat, chat.server, scope, words);
    await vi.waitFor(() => expect(spared()).toBe(true));
    document.querySelector<HTMLDialogElement>('dialog')!.remove();
  }
  expect(sent.filter((l) => l.includes('SEARCH '))).toEqual([]);
  // (That #secret is one was known by the last time: no other matters.)
  expect(sent.filter((l) => l.includes('MODE '))).toHaveLength(2);
  server.modes = { '#secret': '+nt', '#mute': '+nt' };
  feed(':op!u@h MODE #secret -E');
  openSearch(chat, chat.server, scope, 'salary');
  await vi.waitFor(() => expect(sent.filter((l) => l.includes('SEARCH '))).toHaveLength(1));
  scope.dispose();
  document.body.replaceChildren();
});

test('a channel that demands encryption counts, also when it was turned off here', async () => {
  const network = new Network();
  const { chat, feed } = await setup(network);
  const { encryption } = chat;
  feed(':me!u@h JOIN #room', ':me!u@h JOIN #other');
  const [room, other] = [chat.find('#room')!, chat.find('#other')!];
  expect(encryption.secrets()).toBe(false);
  // Nobody has turned it on or written there.
  feed(':op!u@h MODE #room +E');
  expect([encryption.secrets(), encryption.secrets(room), encryption.secrets(other)]).toEqual([true, true, false]);
  feed(':op!u@h MODE #room -E');
  expect(encryption.secrets()).toBe(false);
  await encryption.turn(room, true);
  await encryption.turn(room, false);
  expect([encryption.secrets(), encryption.secrets(room), encryption.secrets(other)]).toEqual([true, true, false]);
});

test('a channel demands encryption by the name of the mode, too', async () => {
  const network = new Network();
  const { chat, feed } = await setup(network);
  feed(':srv 964 me 4:moderated=m 4:ferrix.chat/encrypted=E', ':me!u@h JOIN #room');
  const room = chat.find('#room')!;
  expect(chat.encryption.encrypts(room)).toBe(false);
  feed(':op!u@h PROP #room +ferrix.chat/encrypted');
  expect(chat.encryption.encrypts(room)).toBe(true);
  feed(':op!u@h PROP #room -ferrix.chat/encrypted');
  expect(chat.encryption.encrypts(room)).toBe(false);
});

test('the switch for encryption is there where it can be used, or is on', async () => {
  const names = ':srv 964 me 4:moderated=m 4:ferrix.chat/encrypted=E';
  for (const named of [false, true]) {
    for (const [policy, on, there] of [['optional', false, true], ['off', false, false], ['off', true, true]] as const) {
      const { chat, feed } = await setup(new Network(), { policy });
      if (named) feed(names);
      feed(':me!u@h JOIN #room', `:srv 353 me = #room :@me`, ':srv 366 me #room :End');
      (chat.client as unknown as { caps: Set<string> }).caps.delete('labeled-response');
      if (on) feed(':op!u@h MODE #room +E');
      const scope = new Scope();
      await openChannelSettings(chat, chat.find('#room')!, scope);
      const input = document.getElementById('channel-mode-E') as HTMLInputElement | null;
      const what = `${policy} on=${on} named=${named}`;
      expect(!!input, what).toBe(there);
      if (input) expect(input.checked, what).toBe(on);
      expect(document.getElementById('channel-mode-m'), what).not.toBeNull();
      if (input) expect(document.querySelector('label[for="channel-mode-E"]')?.textContent, what).toContain('Only end-to-end encrypted messages');
      scope.dispose();
      document.body.replaceChildren();
    }
  }
});

describe('keys that are not deleted in time', () => {
  /** An IndexedDB that deletes only when told to. */
  const slow = () => {
    const asked: { name: string; done: (err?: Error) => void }[] = [];
    vi.stubGlobal('indexedDB', {
      deleteDatabase: (name: string) => {
        const request: { onsuccess?: () => void; onerror?: () => void; error?: Error } = {};
        asked.push({ name, done: (err) => (err ? ((request.error = err), request.onerror?.()) : request.onsuccess?.()) });
        return request;
      },
    });
    return asked;
  };
  const noted = 'ferrix.e2ee.drop ';
  const left = () => Object.keys({ ...localStorage }).filter((k) => k.startsWith(noted)).map((k) => k.slice(noted.length)).sort();
  beforeEach(() => void vi.spyOn(console, 'warn').mockImplementation(() => undefined));
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  test('are deleted by the next page', async () => {
    const { chat, mine } = await setup(new Network());
    vi.spyOn(mine.store, 'destroy').mockReturnValue(new Promise(() => undefined));
    vi.useFakeTimers();
    const gone = chat.encryption.leave(false);
    // Noted before anything else: the page may end at any time.
    expect(left()).toEqual([expect.stringContaining('ferrix-e2ee')]);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(await gone).toBe(false);
    forgetEncryption();
    const [name] = left();
    expect(name).toMatch(/ me$/);
    // The next page.
    const asked = slow();
    const finished = finishDrops();
    expect(asked.map((a) => a.name)).toEqual([name]);
    expect(left()).toEqual([name]);
    asked[0]!.done();
    await finished;
    expect(left()).toEqual([]);
    await finishDrops();
    expect(asked).toHaveLength(1);
  });

  test('stay noted while that fails, each for itself', async () => {
    dropLater('one');
    dropLater('two');
    dropLater('one');
    expect(left()).toEqual(['one', 'two']);
    const asked = slow();
    const finished = finishDrops();
    asked.find((a) => a.name === 'one')!.done(new Error('no'));
    asked.find((a) => a.name === 'two')!.done();
    await finished;
    expect(left()).toEqual(['one']);
  });

  test('stay noted when another tab finishes one at the same moment', () => {
    dropLater('ours');
    // Whatever this tab has read of the notes, the other one adds its own
    // right after.
    const { getItem } = Storage.prototype;
    let other = () => {
      other = () => undefined;
      dropLater('theirs');
    };
    vi.spyOn(Storage.prototype, 'getItem').mockImplementation(function (this: Storage, key: string) {
      const value = getItem.call(this, key);
      if (key.startsWith('ferrix.e2ee.drop')) other();
      return value;
    });
    dropSettled('ours');
    other();
    expect(left()).toEqual(['theirs']);
  });

  test('are not noted after a logout that worked, nor once in use again', async () => {
    const network = new Network();
    const first = await setup(network);
    const name = `ferrix-e2ee ${first.chat.client.url} me`;
    vi.spyOn(first.mine.store, 'destroy').mockImplementation(() => dropDatabase(name));
    expect(await first.chat.encryption.leave(false)).toBe(true);
    expect(left()).toEqual([]);
    // Logged in again while an old deletion is still noted.
    dropLater(name);
    dropLater('of somebody else');
    await setup(network);
    expect(left()).toEqual(['of somebody else']);
  });

  test('nothing else in the storage is taken for one', async () => {
    const asked = slow();
    for (const key of ['ferrix.e2ee.drop', 'ferrix.e2ee', 'ferrix.e2ee.dropped x', 'x ferrix.e2ee.drop y']) localStorage.setItem(key, '["a"]');
    await finishDrops();
    expect(asked).toEqual([]);
  });

  test('are deleted also where nothing can be noted', async () => {
    const refuse = () => {
      throw new Error('blocked');
    };
    vi.stubGlobal('localStorage', { getItem: refuse, setItem: refuse, removeItem: refuse, key: refuse, get length() { return refuse(); } });
    const asked = slow();
    const gone = dropDatabase('one');
    asked[0]!.done();
    await gone;
    await finishDrops();
    expect(asked).toHaveLength(1);
  });
});

test('without labels the server cannot be told what it answers: no encryption', async () => {
  const { chat } = fakeChat('me');
  chats.push(chat);
  const { caps } = chat.client as unknown as { caps: Set<string> };
  caps.add('ferrix.chat/e2ee');
  chat.client.isupport.set('ferrix.chat/E2EE', 'optional');
  chat.encryption.policy.value = 'optional';
  chat.client.account.value = 'me';
  chat.client.state.value = 'connected';
  await settled();
  expect(chat.encryption.status.value).toBe('off');
});

test('a changed key is noticed also when the server did not answer at first', async () => {
  const network = new Network();
  const bob = await device(network, 'bob');
  const { chat, hear, texts, mine } = await setup(network);
  await hear(bob, 'bob', ME_BOB, 'psst');
  await vi.waitFor(() => expect(texts('bob')).toEqual(['open: psst']));
  await bob.reset();
  const readers = vi.spyOn(mine, 'readers').mockRejectedValueOnce(new Error('no answer')).mockRejectedValueOnce(new Error('no answer'));
  vi.useFakeTimers();
  const scope = new Scope();
  try {
    const note = encryptionNote(scope, chat, chat.find('bob')!);
    await vi.advanceTimersByTimeAsync(5000);
    expect(note.hidden).toBe(true);
    await vi.advanceTimersByTimeAsync(20_000);
    await vi.waitFor(() => expect(note.hidden).toBe(false));
    expect(note.textContent).toContain('has changed');
    expect(readers).toHaveBeenCalledTimes(3);
    // Answered: not asked again, nor once the conversation is closed.
    await vi.advanceTimersByTimeAsync(200_000);
    expect(readers).toHaveBeenCalledTimes(3);
    readers.mockRejectedValue(new Error('no answer'));
    encryptionNote(scope, chat, chat.find('bob')!);
    await vi.advanceTimersByTimeAsync(1000);
    expect(readers).toHaveBeenCalledTimes(4);
    scope.dispose();
    await vi.advanceTimersByTimeAsync(200_000);
    expect(readers).toHaveBeenCalledTimes(4);
  } finally {
    scope.dispose();
    vi.useRealTimers();
  }
});

test('a logout deletes the keys also while the encryption is starting', async () => {
  const network = new Network();
  const { chat, mine } = await setup(network);
  // The server owes an answer, and never gives it.
  vi.spyOn(mine, 'start').mockReturnValue(new Promise(() => undefined));
  chat.client.state.value = 'closed' as never;
  chat.client.state.value = 'connected';
  const destroy = vi.spyOn(mine.store, 'destroy');
  expect(await chat.encryption.leave(false)).toBe(true);
  expect(destroy).toHaveBeenCalled();
});

describe('while the first encrypted message is being read', () => {
  /** Holds back what the engine reads. */
  const slow = (mine: Engine) => {
    const open = mine.open.bind(mine);
    let go = () => undefined as void;
    const held = new Promise<void>((resolve) => (go = resolve));
    vi.spyOn(mine, 'open').mockImplementation(async (...args) => (await held, open(...args)));
    return () => go();
  };
  afterEach(() => vi.restoreAllMocks());

  test('nothing goes out readable, and what was written goes out encrypted', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, feed, hear, out, texts, mine } = await setup(network);
    feed(':me!u@h JOIN #room', '@account=bob :bob!u@h JOIN #room bob :Bob');
    const room = chat.find('#room')!;
    room.members.value = new Map([['bob', { nick: 'bob', prefix: '', account: 'bob' }], ['me', { nick: 'me', prefix: '', account: 'me' }]] as never);
    feed('@msgid=p;account=bob :bob!u@h PRIVMSG #room :in the open');
    const go = slow(mine);
    await hear(bob, 'bob', '#room', 'psst', '#room');
    chat.say(room, 'top secret');
    chat.say(room, 'the second one');
    chat.react(room, 'p', '👍');
    expect(() => command(chat, room, 'raw PRIVMSG #room :x')).toThrow();
    await settled();
    expect(out()).toEqual([]);
    // It is seen to be on its way.
    expect(room.outgoing.value.map((o) => o.text)).toEqual(['top secret', 'the second one']);
    go();
    await vi.waitFor(() => expect(texts('#room')).toEqual(['in the open', 'open: psst', 'open: top secret', 'open: the second one']));
    await vi.waitFor(() => expect(out()).toHaveLength(3));
    for (const line of out()) expect(line).toContain(MESSAGE_TAG);
    expect(out().join()).not.toMatch(/secret|second|👍/);
    expect(room.outgoing.value).toEqual([]);
  });

  test('a reaction is one, too', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, feed, out, texts, mine } = await setup(network);
    feed(':me!u@h JOIN #room', '@account=bob :bob!u@h JOIN #room bob :Bob', '@msgid=p;account=bob :bob!u@h PRIVMSG #room :in the open');
    const room = chat.find('#room')!;
    room.members.value = new Map([['bob', { nick: 'bob', prefix: '', account: 'bob' }], ['me', { nick: 'me', prefix: '', account: 'me' }]] as never);
    const react = async (to: Place) => feed(`@msgid=r${String(to)};account=bob;${MESSAGE_TAG}=${await bob.seal({ to, reply: 'p', react: '🎉' }, ['me'], false)} :bob!u@h TAGMSG #room`);
    // One that is not for here changes nothing.
    await react('#elsewhere');
    await chat.encryption.idle();
    await settled();
    expect(chat.encryption.encrypts(room)).toBe(false);
    const go = slow(mine);
    await react('#room');
    chat.say(room, 'top secret');
    chat.react(room, 'p', '👍');
    await settled();
    expect(out()).toEqual([]);
    go();
    await vi.waitFor(() => expect(texts('#room')).toEqual(['in the open', 'open: top secret']));
    await vi.waitFor(() => expect(out()).toHaveLength(2));
    for (const line of out()) expect(line).toContain(MESSAGE_TAG);
    expect(room.lines.value.find((l) => l.msgid === 'p')?.reactions).toHaveProperty('🎉');
  });

  test('what was taken back meanwhile does not go out', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, hear, out, mine } = await setup(network);
    const buffer = query(chat, 'bob');
    const go = slow(mine);
    await hear(bob, 'bob', ME_BOB, 'psst');
    chat.say(buffer, 'top secret');
    chat.discard(buffer, buffer.outgoing.value[0]!.id);
    go();
    await chat.encryption.idle();
    await settled();
    expect(out()).toEqual([]);
  });

  test('one that is not for here changes nothing: it goes out as before', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, feed, hear, out, mine } = await setup(network);
    feed(':me!u@h JOIN #room');
    const room = chat.find('#room')!;
    const go = slow(mine);
    await hear(bob, 'bob', '#elsewhere', 'psst', '#room');
    chat.say(room, 'good morning');
    expect(out()).toEqual([]);
    go();
    await vi.waitFor(() => expect(out()).toEqual([expect.stringContaining('PRIVMSG #room :good morning')]));
    expect(chat.encryption.encrypts(room)).toBe(false);
  });
});

describe('when the storage of the browser fails', () => {
  beforeEach(() => void vi.spyOn(console, 'warn').mockImplementation(() => undefined));
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  test('a message is shown as unreadable, and read later', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, feed, hear, out, texts, mine } = await setup(network);
    vi.useFakeTimers();
    const open = mine.open.bind(mine);
    const failing = vi.spyOn(mine, 'open').mockRejectedValue(new Error('IndexedDB failed'));
    await hear(bob, 'bob', ME_BOB, 'psst');
    feed('@msgid=q;account=bob :bob!u@h PRIVMSG me :in the open');
    await vi.waitFor(() => expect(chat.find('bob')?.lines.value.find((l) => l.crypt)?.crypt?.state).toBe('unknown'));
    // It is encrypted all the same.
    const buffer = chat.find('bob')!;
    expect(chat.encryption.encrypts(buffer)).toBe(true);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(texts('bob').some((l) => l.includes('psst'))).toBe(false);
    failing.mockImplementation(open);
    await vi.advanceTimersByTimeAsync(60_000);
    await vi.waitFor(() => expect(texts('bob')).toContain('open: psst'));
    // Read: nothing is tried any more.
    failing.mockClear();
    await vi.advanceTimersByTimeAsync(3_000_000);
    expect(failing).not.toHaveBeenCalled();
    expect(out()).toEqual([]);
  });

  test('it is not tried all the time, nor after a logout', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, hear, mine } = await setup(network);
    vi.useFakeTimers();
    const failing = vi.spyOn(mine, 'open').mockRejectedValue(new Error('IndexedDB failed'));
    await hear(bob, 'bob', ME_BOB, 'psst');
    await vi.waitFor(() => expect(chat.find('bob')?.lines.value[0]?.crypt?.state).toBe('unknown'));
    failing.mockClear();
    await vi.advanceTimersByTimeAsync(3_600_000);
    expect(failing.mock.calls.length).toBeGreaterThan(5);
    expect(failing.mock.calls.length).toBeLessThan(40);
    await chat.encryption.leave(false);
    failing.mockClear();
    await vi.advanceTimersByTimeAsync(3_600_000);
    expect(failing).not.toHaveBeenCalled();
  });
});

describe('names', () => {
  test.each(['constructor', '__proto__', 'toString'])('%s is a nick like any other', async (nick) => {
    const network = new Network();
    await device(network, nick.toLowerCase());
    const { chat, out, texts } = await setup(network, { online: Object.fromEntries([[nick, nick]]) });
    const buffer = query(chat, nick);
    expect(chat.encryption.peerOf(buffer)).toBeUndefined();
    expect(chat.encryption.stranger(buffer)).toBeUndefined();
    await chat.encryption.turn(buffer, true);
    chat.say(buffer, 'top secret');
    await vi.waitFor(() => expect(texts(nick)).toEqual(['open: top secret']));
    expect(out()).toHaveLength(1);
    // Remembered, also by the next page.
    expect(JSON.parse(localStorage.getItem('ferrix.e2ee')!)).toHaveProperty('me');
    expect(chat.encryption.peerOf(buffer)).toBe(nick.toLowerCase());
    chat.encryption.renamed(buffer, nick, 'other');
    chat.encryption.renamed(buffer, 'other', nick);
    expect(chat.encryption.peerOf(buffer)).toBe(nick.toLowerCase());
  });

  test('a renamed channel is searched with what was said before', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, feed, hear, texts } = await setup(network);
    feed(':me!u@h JOIN #old');
    await hear(bob, 'bob', '#old', 'the treasure map', '#old');
    await vi.waitFor(() => expect(texts('#old')).toEqual(['open: the treasure map']));
    feed(':srv RENAME #old #New :moved');
    const buffer = chat.find('#new')!;
    await hear(bob, 'bob', '#new', 'another treasure', '#New');
    await vi.waitFor(() => expect(texts('#New')).toHaveLength(2));
    const found = async (where?: typeof buffer, limit = 10) => (await chat.encryption.search(['treasure'], undefined, where, limit)).map(({ name, kept }) => [name, kept.content.text]);
    const both = [['#New', 'another treasure'], ['#New', 'the treasure map']];
    expect(new Set(await found(buffer))).toEqual(new Set(both));
    expect(new Set(await found())).toEqual(new Set(both));
    expect(await found(buffer, 1)).toHaveLength(1);
    // Another channel took the name: what is said there is not from here.
    feed(':me!u@h JOIN #old');
    expect((await found(buffer)).map(([, text]) => text)).toEqual(['another treasure']);
  });
});

describe('a name that changes while a message is encrypted', () => {
  /** Holds back the first message the engine encrypts. */
  const slow = (mine: Engine) => {
    const seal = mine.seal.bind(mine);
    let go = () => undefined as void;
    const held = new Promise<void>((resolve) => (go = resolve));
    const spy = vi.spyOn(mine, 'seal').mockImplementation(async (...args) => {
      const value = await seal(...args);
      await held;
      return value;
    });
    return { go: () => go(), spy };
  };
  afterEach(() => vi.restoreAllMocks());
  const sealedIn = (line: string) => /e2ee=([^; ]+)/.exec(line)![1]!;

  test('of a channel', async () => {
    const network = new Network();
    const bob = await device(network, 'bob');
    const { chat, feed, hear, out, texts, mine } = await setup(network);
    feed(':me!u@h JOIN #old');
    const room = chat.find('#old')!;
    room.members.value = new Map([['bob', { nick: 'bob', prefix: '', account: 'bob' }], ['me', { nick: 'me', prefix: '', account: 'me' }]] as never);
    const id = await hear(bob, 'bob', '#old', 'psst', '#old');
    await vi.waitFor(() => expect(texts('#old')).toEqual(['open: psst']));
    const { go, spy } = slow(mine);
    chat.say(room, 'top secret');
    chat.react(room, id, '👍');
    await vi.waitFor(() => expect(spy).toHaveBeenCalled());
    feed(':srv RENAME #old #New :moved');
    go();
    await vi.waitFor(() => expect(out()).toHaveLength(2));
    expect(out()[0]).toContain(' PRIVMSG #New ');
    expect(out()[1]).toMatch(/ TAGMSG #New\b/);
    await bob.receive();
    // Encrypted for where it went, too.
    for (const [i, line] of out().entries()) expect(await bob.open(sealedIn(line), { account: 'me', to: '#new', id: `x${i}`, time: Date.now() })).toMatchObject({ ok: true });
    await vi.waitFor(() => expect(room.outgoing.value).toEqual([]));
  });

  test('of whom it is for', async () => {
    const network = new Network();
    await device(network, 'bob');
    const { chat, feed, out, mine } = await setup(network);
    feed(':me!u@h JOIN #room', '@account=bob :bob!u@h JOIN #room bob :Bob');
    const buffer = query(chat, 'bob');
    await chat.encryption.turn(buffer, true);
    const { go, spy } = slow(mine);
    chat.say(buffer, 'top secret');
    await vi.waitFor(() => expect(spy).toHaveBeenCalled());
    feed(':bob!u@h NICK robert');
    expect(buffer.name.value).toBe('robert');
    go();
    await vi.waitFor(() => expect(out()).toHaveLength(1));
    expect(out()[0]).toContain(' PRIVMSG robert ');
  });
});

describe('another account logs in while the keys of the first are loaded', () => {
  const start = async () => {
    const network = new Network();
    const fake = await setup(network, { account: null });
    const loading: { name: string; done: () => Promise<void>; dispose: ReturnType<typeof vi.fn> }[] = [];
    (fake.chat.encryption as unknown as { load: unknown }).load = (_: unknown, name: string) =>
      new Promise((resolve) => {
        const account = name.split(' ').at(-1)!;
        const dispose = vi.fn();
        loading.push({ name: account, dispose, done: async () => resolve({ engine: await device(network, account), directory: { ...network.directory(account), dispose } }) });
      });
    const log = (account: string | null) => (fake.chat.client.account.value = account);
    const running = () => (fake.chat.encryption as unknown as { engine: { options: { account: string } } | null }).engine?.options.account;
    return { ...fake, loading, log, running };
  };

  test('it gets its own', async () => {
    const { chat, loading, log, running } = await start();
    log('ann');
    log('ben');
    log('cem');
    expect(loading.map((l) => l.name)).toEqual(['ann']);
    await loading[0]!.done();
    await vi.waitFor(() => expect(loading.map((l) => l.name)).toEqual(['ann', 'cem']));
    expect(loading[0]!.dispose).toHaveBeenCalled();
    expect(running()).toBeUndefined();
    await loading[1]!.done();
    await vi.waitFor(() => expect(running()).toBe('cem'));
    await vi.waitFor(() => expect(chat.encryption.status.value).toBe('ready'));
    expect(loading[1]!.dispose).not.toHaveBeenCalled();
  });

  test('the first one stays if it is back', async () => {
    const { chat, loading, log, running } = await start();
    log('ann');
    log('ben');
    log('ann');
    await loading[0]!.done();
    await vi.waitFor(() => expect(chat.encryption.status.value).toBe('ready'));
    await settled();
    expect([running(), loading.length]).toEqual(['ann', 1]);
  });

  test('nobody has any after a logout', async () => {
    const { chat, loading, log, running } = await start();
    log('ann');
    log(null);
    await loading[0]!.done();
    await vi.waitFor(() => expect(loading[0]!.dispose).toHaveBeenCalled());
    await settled();
    expect([running(), chat.encryption.status.value]).toEqual([undefined, 'guest']);
  });
});

test('a message deleted while the page was closed is not found any more', async () => {
  const network = new Network();
  const bob = await device(network, 'bob');
  const first = await setup(network);
  const day = (n: number) => new Date(Date.UTC(2026, 0, n)).toISOString();
  const line = async (id: string, n: number, more: { text?: string; reply?: string; react?: string }) => {
    const value = await bob.seal({ to: ME_BOB, ...more }, ['me'], true);
    return { id, line: `time=${day(n)};msgid=${id};account=bob;${MESSAGE_TAG}=${value} :bob!u@h ${more.react ? 'TAGMSG me' : `PRIVMSG me :${FALLBACK_TEXT}`}` };
  };
  const all = [await line('m1', 1, { text: 'old treasure' }), await line('m2', 2, { text: 'first treasure' }), await line('m3', 3, { text: 'second treasure' }), await line('r', 4, { reply: 'm2', react: '🎉' }), await line('m5', 5, { text: 'third treasure' }), await line('m6', 6, { text: 'new treasure' })];
  first.feed(...all.map((l) => `@${l.line}`));
  await vi.waitFor(() => expect(first.texts('bob')).toHaveLength(5));
  const found = async () => (await first.mine.search(['treasure'], {}, 10)).map((k) => k.id).sort();
  expect(await found()).toEqual(['m1', 'm2', 'm3', 'm5', 'm6']);

  // The next page: nothing is shown yet.
  const { chat, feed } = await setup(network, {}, first.mine);
  query(chat, 'bob');
  const page = async (...lines: string[]) => {
    feed(':srv BATCH +h chathistory bob', ...lines.map((l) => `@batch=h;${l}`), ':srv BATCH -h');
    await chat.encryption.idle();
    await settled();
    await chat.encryption.idle();
  };
  // Another history: it says nothing about these.
  const other = [await line('x1', 1, { text: 'something' }), await line('x9', 9, { text: 'else' })];
  await page(...other.map((l) => l.line));
  expect(await found()).toHaveLength(5);
  // The third message is gone. The page starts after the first one, ends
  // before the last, and does not show the reaction.
  await page(all[1]!.line, all[4]!.line);
  expect(await found()).toEqual(['m1', 'm2', 'm5', 'm6']);
  const reaction = await first.mine.open(/e2ee=([^; ]+)/.exec(all[3]!.line)![1]!, { account: 'bob', to: ME_BOB, id: 'r', time: 4 });
  expect(reaction).toMatchObject({ ok: true, content: { react: '🎉' } });
});

test('what is missing in the history of one is not deleted from that of another', async () => {
  const network = new Network();
  const [bob, carol] = [await device(network, 'bob'), await device(network, 'carol')];
  const first = await setup(network, { online: { bob: 'bob', carol: 'carol' } });
  const line = async (from: Engine, name: string, id: string, n: number) => {
    const value = await from.seal({ to: name === 'bob' ? ME_BOB : dmPlace('me', name), text: `${id} treasure` }, ['me'], true);
    return `time=${new Date(Date.UTC(2026, 0, n)).toISOString()};msgid=${id};account=${name};${MESSAGE_TAG}=${value} :${name}!u@h PRIVMSG me :${FALLBACK_TEXT}`;
  };
  const all = [await line(bob, 'bob', 'b1', 1), await line(carol, 'carol', 'c2', 2), await line(bob, 'bob', 'b3', 3), await line(bob, 'bob', 'b4', 4)];
  first.feed(...all.map((l) => `@${l}`));
  await vi.waitFor(() => expect([first.texts('bob'), first.texts('carol')].map((t) => t.length)).toEqual([3, 1]));
  const found = async () => (await first.mine.search(['treasure'], {}, 10)).map((k) => k.id).sort();
  await first.chat.encryption.idle();
  expect(await found()).toEqual(['b1', 'b3', 'b4', 'c2']);

  const { chat, feed } = await setup(network, { online: {} }, first.mine);
  query(chat, 'bob');
  feed(':srv BATCH +h chathistory bob', `@batch=h;${all[0]!}`, `@batch=h;${all[3]!}`, ':srv BATCH -h');
  await chat.encryption.idle();
  await settled();
  await chat.encryption.idle();
  // Bob's third is gone, Carol's is not.
  expect(await found()).toEqual(['b1', 'b4', 'c2']);
});

test('nothing is taken for deleted while it is unknown who a conversation is with', async () => {
  const network = new Network();
  await device(network, 'bob');
  await device(network, 'carol');
  const first = await setup(network, { online: { bob: 'bob', carol: 'carol' } });
  const own = async (id: string, n: number, to: string) => {
    const value = await first.mine.seal({ to: dmPlace('me', to), text: `${id} treasure` }, [to], true);
    return `time=${new Date(Date.UTC(2026, 0, n)).toISOString()};msgid=${id};account=me;${MESSAGE_TAG}=${value} :me!u@h PRIVMSG ${to} :${FALLBACK_TEXT}`;
  };
  const all = [await own('b1', 1, 'bob'), await own('c2', 2, 'carol'), await own('b3', 3, 'bob')];
  first.feed(...all.map((l) => `@${l}`));
  await vi.waitFor(() => expect([first.texts('bob'), first.texts('carol')].map((t) => t.length)).toEqual([2, 1]));
  await first.chat.encryption.idle();
  const found = async () => (await first.mine.search(['treasure'], {}, 10)).map((k) => k.id).sort();
  expect(await found()).toEqual(['b1', 'b3', 'c2']);

  // As on another device, which does not know Bob's account yet.
  forgetEncryption();
  localStorage.clear();
  const { chat, feed } = await setup(network, { online: {} }, first.mine);
  expect(chat.encryption.peerOf(query(chat, 'bob'))).toBeUndefined();
  feed(':srv BATCH +h chathistory bob', `@batch=h;${all[0]!}`, `@batch=h;${all[2]!}`, ':srv BATCH -h');
  await chat.encryption.idle();
  await settled();
  await chat.encryption.idle();
  expect(await found()).toEqual(['b1', 'b3', 'c2']);
});

test('a message of the same time as the last one of a page is not taken for deleted', async () => {
  const network = new Network();
  const bob = await device(network, 'bob');
  const first = await setup(network);
  const line = async (id: string, n: number) => {
    const value = await bob.seal({ to: ME_BOB, text: `${id} treasure` }, ['me'], true);
    return `time=${new Date(Date.UTC(2026, 0, n)).toISOString()};msgid=${id};account=bob;${MESSAGE_TAG}=${value} :bob!u@h PRIVMSG me :${FALLBACK_TEXT}`;
  };
  // The page ends between the two of the third.
  const all = [await line('m1', 1), await line('m2', 2), await line('m3', 3), await line('m4', 3)];
  first.feed(...all.map((l) => `@${l}`));
  await vi.waitFor(() => expect(first.texts('bob')).toHaveLength(4));
  const found = async () => (await first.mine.search(['treasure'], {}, 10)).map((k) => k.id).sort();
  const page = [':srv BATCH +h chathistory bob', `@batch=h;${all[0]!}`, `@batch=h;${all[2]!}`, ':srv BATCH -h'];
  const done = async (chat: Chat) => {
    await chat.encryption.idle();
    await settled();
    await chat.encryption.idle();
  };

  // Not shown, as after a reload: what is kept decrypted stays.
  const second = await setup(network, {}, first.mine);
  query(second.chat, 'bob');
  second.feed(...page);
  await done(second.chat);
  expect(await found()).toEqual(['m1', 'm3', 'm4']);

  // Shown: it stays on the screen as well.
  first.feed(...page);
  await done(first.chat);
  expect(await found()).toEqual(['m1', 'm3', 'm4']);
  const redacted = first.chat.find('bob')!.lines.value.filter((l) => l.redacted).map((l) => l.msgid);
  expect(redacted).toEqual(['m2']);
});

test('a message deleted while one was away is forgotten here, too', async () => {
  const network = new Network();
  const bob = await device(network, 'bob');
  const { chat, feed, hear, mine, texts } = await setup(network);
  const time = new Date(Date.now() - 1000).toISOString();
  feed(`@time=${time};msgid=before;account=bob :bob!u@h PRIVMSG me :before`);
  const id = await hear(bob, 'bob', ME_BOB, 'the treasure map');
  await vi.waitFor(() => expect(texts('bob')).toEqual(['before', 'open: the treasure map']));
  const later = new Date(Date.now() + 1000).toISOString();
  feed(
    ':srv BATCH +h chathistory bob',
    `@batch=h;time=${time};msgid=before;account=bob :bob!u@h PRIVMSG me :before`,
    `@batch=h;time=${later};msgid=after;account=bob :bob!u@h PRIVMSG me :after`,
    ':srv BATCH -h',
  );
  await vi.waitFor(() => expect(chat.find('bob')!.lines.value.find((l) => l.msgid === id)?.redacted).toBe(true));
  await chat.encryption.idle();
  expect(await mine.search(['treasure'], {}, 10)).toEqual([]);
});
