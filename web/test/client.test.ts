import { describe, expect, it } from 'vitest';

import { type IrcClient, joinMultiline, WANTED_CAPS } from '../src/irc/client';
import { parse } from '../src/irc/message';
import { fakeChat } from './helpers';

describe('client', () => {
  it('joins multiline batches', () => {
    const lines = [
      '@batch=x :a!u@h PRIVMSG #c :first',
      '@batch=x;draft/multiline-concat :a!u@h PRIVMSG #c : half',
      '@batch=x :a!u@h PRIVMSG #c :second',
    ].map((l) => parse(l)!);
    const msg = joinMultiline({ type: 'draft/multiline', params: ['#c'], tags: { msgid: 'm1' }, messages: lines });
    expect(msg.params).toEqual(['#c', 'first half\nsecond']);
    expect(msg.tags.msgid).toBe('m1');
    expect(msg.source?.name).toBe('a');
  });
});

describe('capabilities', () => {
  /** A client in the registration, with an account to log in to if `login`. */
  function registering(login = true) {
    const { chat, feed, sent } = fakeChat();
    const raw = chat.client as unknown as { capListing: boolean; caps: Set<string>; options: Parameters<IrcClient['connect']>[0] };
    raw.capListing = true;
    raw.caps.clear();
    raw.options = { url: 'ws://irc.test', nick: 'me', ...(login ? { credentials: { account: 'me', password: 'pw' } } : {}) };
    const requests = () => sent.filter((l) => l.startsWith('CAP REQ ')).map((l) => l.slice('CAP REQ '.length).replace(/^:/, ''));
    return { chat, feed, sent, requests };
  }
  const all = WANTED_CAPS.map((c) => (c === 'sasl' ? 'sasl=PLAIN' : c)).join(' ');

  it('asks for all it wants in lines that are not too long, answers included', () => {
    const { feed, sent, requests } = registering();
    feed(`:irc.test CAP * LS :${all}`);
    const wanted = WANTED_CAPS.filter((c) => c !== 'draft/metadata-2');
    expect(requests().flatMap((r) => r.split(' '))).toEqual(wanted);
    for (const line of sent) expect(line.length).toBeLessThanOrEqual(510);
    for (const names of requests()) expect(`:${'s'.repeat(63)} CAP ${'n'.repeat(32)} ACK :${names}`.length).toBeLessThanOrEqual(510);
  });

  it('logs in once every request is answered, whichever way', () => {
    for (const refused of [-1, 1]) {
      const { chat, feed, sent, requests } = registering();
      feed(`:irc.test CAP * LS :${all}`);
      const lists = requests();
      expect(lists.length).toBeGreaterThan(1);
      lists.forEach((names, i) => {
        expect(sent.filter((l) => l.startsWith('AUTHENTICATE'))).toEqual([]);
        feed(`:irc.test CAP * ${i === refused ? 'NAK' : 'ACK'} :${names}`);
      });
      expect(sent.filter((l) => l.startsWith('AUTHENTICATE'))).toEqual(['AUTHENTICATE PLAIN']);
      expect(sent).not.toContain('CAP END');
      // Only what a refused request asked for is missing.
      const caps = (chat.client as unknown as { caps: Set<string> }).caps;
      expect([...caps]).toEqual(lists.filter((_, i) => i !== refused).flatMap((names) => names.split(' ')));
    }
  });

  it('ends the negotiation once, also with nothing to ask for', () => {
    const { feed, sent, requests } = registering(false);
    feed(`:irc.test CAP * LS :${all}`);
    for (const names of requests()) {
      expect(sent).not.toContain('CAP END');
      feed(`:irc.test CAP * ACK :${names}`);
    }
    // What is new later is asked for, and its answer ends nothing.
    feed(':irc.test CAP me DEL :batch', ':irc.test CAP me NEW :batch', ':irc.test CAP me ACK :batch');
    expect(requests().at(-1)).toBe('batch');
    expect(sent.filter((l) => l === 'CAP END')).toHaveLength(1);

    const bare = registering(false);
    bare.feed(':irc.test CAP * LS :example/unknown');
    expect(bare.sent).toEqual(['CAP END']);
  });

  it('waits for what became available during the registration', () => {
    const { feed, sent } = registering(false);
    feed(':irc.test CAP * LS :batch', ':irc.test CAP * NEW :setname', ':irc.test CAP * ACK :batch');
    expect(sent).not.toContain('CAP END');
    feed(':irc.test CAP * ACK :setname');
    expect(sent.at(-1)).toBe('CAP END');
  });
});

describe('send pacing', () => {
  it('queues a burst beyond the flood limit and sends it over time, PONG first', async () => {
    const { vi } = await import('vitest');
    vi.useFakeTimers();
    try {
      const { chat, sent } = fakeChat();
      const client = chat.client;
      for (let i = 0; i < 40; i++) client.send('JOIN', [`#c${i}`]);
      expect(sent.length).toBeLessThanOrEqual(14);
      expect(client.queued).toBeGreaterThan(0);
      client.send('PONG', ['x']);
      vi.advanceTimersByTime(200);
      expect(sent.find((l) => l.startsWith('PONG'))).toBeDefined();
      // Ahead of the 26 JOINs still waiting.
      expect(sent.indexOf('PONG x')).toBeLessThanOrEqual(14);
      vi.advanceTimersByTime(10_000);
      expect(sent.filter((l) => l.startsWith('JOIN'))).toHaveLength(40);
      expect(client.queued).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('charges multiline batch lines what the server advertises, so a long message goes out at once', () => {
    const { chat, sent } = fakeChat();
    chat.client.isupport.set('ferrix.chat/MULTILINE-COST', '0.1');
    const lines = Array.from({ length: 60 }, (_, i) => `line ${i}`).join('\n');
    chat.say(chat.buffer('#x', 'channel'), lines);
    expect(sent.filter((l) => l.includes('PRIVMSG #x'))).toHaveLength(60);
  });

  it('paces multiline batch lines as commands on a server that does not discount them', () => {
    for (const advertised of [undefined, 'junk', '0']) {
      const { chat, sent } = fakeChat();
      if (advertised !== undefined) chat.client.isupport.set('ferrix.chat/MULTILINE-COST', advertised);
      const lines = Array.from({ length: 60 }, (_, i) => `line ${i}`).join('\n');
      chat.say(chat.buffer('#x', 'channel'), lines);
      // The burst only: the rest waits for the bucket.
      expect(sent.filter((l) => l.includes('PRIVMSG #x')).length).toBeLessThan(15);
      expect(chat.client.queued).toBeGreaterThan(40);
      chat.client.disconnect();
    }
  });
  it('sends logout lines ahead of a full queue, in order, and reports them sent', async () => {
    const { vi } = await import('vitest');
    vi.useFakeTimers();
    try {
      const { chat, sent } = fakeChat();
      const client = chat.client;
      for (let i = 0; i < 60; i++) client.send('JOIN', [`#c${i}`]);
      const first = client.sendFirst('ACCOUNT', ['TOKEN', 'REVOKE']);
      const second = client.sendFirst('ACCOUNT', ['LOGINTOKEN', 'REVOKE', 't']);
      vi.advanceTimersByTime(400);
      await expect(Promise.all([first, second])).resolves.toEqual([true, true]);
      const revokes = sent.filter((l) => l.startsWith('ACCOUNT'));
      expect(revokes).toEqual(['ACCOUNT TOKEN REVOKE', 'ACCOUNT LOGINTOKEN REVOKE t']);
      expect(sent.filter((l) => l.startsWith('JOIN')).length).toBeLessThan(20);
      client.disconnect();
      expect(sent.at(-1)).toBe('QUIT Leaving');
      expect(client.queued).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('times a labelled request from when it is sent, and ends one never sent', async () => {
    const { vi } = await import('vitest');
    vi.useFakeTimers();
    try {
      const { chat, sent } = fakeChat();
      const client = chat.client;
      (client as unknown as { caps: Set<string> }).caps.add('labeled-response');
      for (let i = 0; i < 14; i++) client.send('JOIN', [`#c${i}`]);
      let answered: unknown = null;
      void client.request('WHO', ['#x']).then((m) => (answered = m));
      // Waiting for the bucket does not count against the answer's time.
      vi.advanceTimersByTime(400);
      expect(sent.some((l) => l.includes('WHO #x'))).toBe(true);
      vi.advanceTimersByTime(14_000);
      await Promise.resolve();
      expect(answered).toBeNull();
      vi.advanceTimersByTime(1_000);
      await Promise.resolve();
      expect(answered).toEqual([]);

      for (let i = 0; i < 20; i++) client.send('JOIN', [`#d${i}`]);
      let dropped: unknown = null;
      void client.request('WHO', ['#y']).then((m) => (dropped = m));
      client.disconnect();
      await Promise.resolve();
      expect(dropped).toEqual([]);
      expect(sent.some((l) => l.includes('WHO #y'))).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });
});
