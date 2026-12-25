/** Encrypted conversations in the chat: what goes out, and what never does. */

import { afterEach, describe, expect, test, vi } from 'vitest';

import type { Engine } from '../src/e2ee/engine';
import { FALLBACK_TEXT, MESSAGE_TAG, type Place, dmPlace } from '../src/e2ee/wire';
import { forgetEncryption } from '../src/encryption';
import type { Message } from '../src/irc/message';
import type { Chat } from '../src/state';
import { Network, device } from './e2ee-network';
import { fakeChat, serve } from './helpers';

const ME_BOB = dmPlace('me', 'bob');

interface Setup {
  policy?: string;
  /** The accounts of the nicks that are online. */
  online?: Record<string, string>;
  account?: string | null;
  engine?: 'broken';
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

async function setup(network: Network, { policy = 'optional', online = { bob: 'bob' }, account = 'me', engine }: Setup = {}, own?: Engine) {
  const fake = fakeChat('me');
  const { chat, feed, sent } = fake;
  chats.push(chat);
  const raw = chat.client as unknown as { caps: Set<string> };
  raw.caps.add('ferrix.chat/e2ee').add('account-tag');
  const mine = own ?? (await device(network, 'me'));
  (chat.encryption as unknown as { load: unknown }).load = () => (engine === 'broken' ? Promise.reject(new Error('no storage')) : Promise.resolve({ engine: mine, directory: { ...network.directory('me'), dispose: () => undefined } }));
  let ids = 0;
  serve(fake, (msg: Message) => {
    const [target = '', text = ''] = msg.params;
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
  return { ...fake, hear, texts, out, mine };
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
    chat.say(buffer, `start ${'word '.repeat(1200)}end`);
    await vi.waitFor(() => expect(buffer.outgoing.value).toEqual([]));
    expect(out().length).toBeGreaterThan(1);
    expect(out().every((l) => l.includes(`${MESSAGE_TAG}=1:`) && !l.includes('word'))).toBe(true);
    expect(texts('bob').length).toBe(out().length);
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
