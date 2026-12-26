import { afterEach, describe, expect, it, vi } from 'vitest';

import type { Message } from '../src/irc/message';
import { formatTime, parseTime } from '../src/irc/message';
import { type Buffer, type Chat, MAX_LINES, isMessage } from '../src/state';
import { Scope } from '../src/ui/dom';
import { messagePane } from '../src/ui/messages';
import { fakeChat, serve, settled } from './helpers';

const START = Date.parse('2026-05-01T00:00:00.000Z');

interface Stored {
  id: string;
  time: number;
  line: string;
}

/** A server that keeps a history of #c and answers `CHATHISTORY` for it. */
function withHistory(count: number) {
  const fake = fakeChat();
  const stored: Stored[] = [];
  const store = (id: string, line: string, at = stored.length) => stored.push({ id, time: START + at * 1000, line });
  for (let i = 0; i < count; i++) store(`m${i}`, `:bob!b@h PRIVMSG #c :line ${i}`);
  const asked: string[][] = [];
  let batches = 0;
  const page = ({ params: [sub, , from = '', most = '100'] }: Message): string[] => {
    const limit = Number(most);
    const at = from.startsWith('msgid=') ? stored.findIndex((s) => s.id === from.slice(6)) : stored.findIndex((s) => s.time >= parseTime(from.slice(10)));
    let rows: Stored[];
    if (sub === 'BEFORE') rows = stored.slice(0, at).slice(-limit);
    else if (sub === 'AFTER') rows = stored.slice(at + 1).slice(0, limit);
    else rows = (from === '*' ? stored : stored.slice(at + 1)).slice(-limit);
    const id = `h${++batches}`;
    const end = rows.length < limit ? '@draft/chathistory-end ' : '';
    return [`${end}:srv BATCH +${id} chathistory #c`, ...rows.map((r) => `@batch=${id};msgid=${r.id};time=${formatTime(r.time)}${r.line.startsWith('@') ? `;${r.line.slice(1)}` : ` ${r.line}`}`), `:srv BATCH -${id}`];
  };
  serve(fake, (msg) => {
    if (msg.command !== 'CHATHISTORY' || msg.params[0] === 'TARGETS') return undefined;
    asked.push([...msg.params]);
    return page(msg);
  });
  fake.feed(':srv 001 me :Welcome', ':me!u@h JOIN #c');
  fake.chat.select('#c');
  const c = fake.chat.find('#c')!;
  return { ...fake, c, stored, store, asked };
}

const texts = (c: Buffer) => c.lines.value.filter((l) => isMessage(l.kind)).map((l) => l.text);

async function toTheTop(chat: Chat, c: Buffer): Promise<void> {
  for (let i = 0; i < 100 && !c.historyDone.value; i++) {
    chat.loadOlder(c);
    await settled();
  }
}

describe('a long history', () => {
  afterEach(() => vi.useRealTimers());

  it('takes reactions that come with their message, which do not fill the page', () => {
    const { chat, feed } = fakeChat();
    feed(':srv 001 me :Welcome', ':me!u@h JOIN #c');
    chat.select('#c');
    const c = chat.find('#c')!;
    const stored = (i: number) => `@batch=h;msgid=m${i};time=${formatTime(START + i * 1000)} :bob!b@h PRIVMSG #c :line ${i}`;
    const context = (id: string, tag: string, parent: string) => `@draft/chathistory-context;batch=h;msgid=${id};time=${formatTime(START + 5_000_000)};${tag};+draft/reply=${parent} :bob!b@h TAGMSG #c`;
    const page = (from: number, count: number, ...after: string[]) =>
      feed(':srv BATCH +h chathistory #c', ...Array.from({ length: count }, (_, i) => stored(from + i)), ...after, ':srv BATCH -h');
    page(200, 50);
    chat.loadOlder(c);
    // Much newer than the page, which starts and ends where it did.
    page(151, 49, context('r1', '+draft/react=x', 'm199'), context('r2', '+draft/react=y', 'm199'), context('r3', '+draft/unreact=y', 'm199'));
    const line = (id: string) => c.lines.peek().find((l) => l.msgid === id);
    expect(line('m199')?.reactions).toEqual({ x: ['bob'] });
    // 49 messages are not a full page, whatever came along with them.
    expect(c.historyDone.value).toBe(true);
  });

  it('goes on down after the last message of a page, not after a newer reaction to it', () => {
    const { chat, feed, sent } = fakeChat();
    feed(':srv 001 me :Welcome', ':me!u@h JOIN #c');
    chat.select('#c');
    const c = chat.find('#c')!;
    const page = (from: number, ...after: string[]) =>
      feed(':srv BATCH +h chathistory #c', ...Array.from({ length: 50 }, (_, i) => `@batch=h;msgid=m${from + i};time=${formatTime(START + (from + i) * 1000)} :bob!b@h PRIVMSG #c :line ${from + i}`), ...after, ':srv BATCH -h');
    page(0);
    // (Newer messages are not loaded.)
    c.newer.value = [];
    chat.loadNewer(c);
    page(50, `@draft/chathistory-context;batch=h;msgid=r1;time=${formatTime(START + 5_000_000)};+draft/react=x;+draft/reply=m99 :bob!b@h TAGMSG #c`);
    chat.loadNewer(c);
    expect(sent.at(-1)).toContain('AFTER #c msgid=m99');
  });

  describe('a reaction taken back while a page with it is still coming', () => {
    const said = (i: number) => `@batch=h;msgid=m${i};time=${formatTime(START + i * 1000)} :bob!b@h PRIVMSG #c :line ${i}`;
    const change = (id: string, tag: string, more = '') => `@${more}msgid=${id};time=${formatTime(START + 5_000_000)};${tag};+draft/reply=m1 :bob!b@h TAGMSG #c`;
    const stored = (id: string, tag: string) => change(id, tag, 'draft/chathistory-context;batch=h;');
    const reactions = (c: Buffer) => c.lines.peek().find((l) => l.msgid === 'm1')?.reactions;
    const ask = (chat: Chat, c: Buffer, request: object) => (chat as unknown as { askHistory: (b: Buffer, r: unknown) => void }).askHistory(c, request);
    const open = () => {
      const { chat, feed } = fakeChat();
      feed(':srv 001 me :Welcome', ':me!u@h JOIN #c');
      chat.select('#c');
      return { chat, feed, c: chat.find('#c')! };
    };

    it('stays away where the message is not loaded yet', () => {
      const { feed, c } = open();
      feed(':srv BATCH +h chathistory #c', said(1), stored('r1', '+draft/react=x'), change('r2', '+draft/unreact=x'), ':srv BATCH -h');
      expect(reactions(c)).toEqual({});
    });

    it('stays away where the message is loaded', () => {
      const { chat, feed, c } = open();
      feed(':srv BATCH +h chathistory #c', said(1), said(2), ':srv BATCH -h');
      ask(chat, c, { kind: 'latest', from: null, gap: null });
      feed(':srv BATCH +h chathistory #c', said(1), stored('r1', '+draft/react=x'), change('r2', '+draft/unreact=x'), said(2), ':srv BATCH -h');
      expect(reactions(c)).toEqual({});
    });

    it('stays away where the page replaces what is loaded', () => {
      const { chat, feed, c } = open();
      feed(':srv BATCH +h chathistory #c', said(1), said(2), ':srv BATCH -h');
      ask(chat, c, { kind: 'restart', from: null, gap: null });
      feed(':srv BATCH +h chathistory #c', said(1), stored('r1', '+draft/react=x'), change('r2', '+draft/unreact=x'), said(2), ':srv BATCH -h');
      expect(reactions(c)).toEqual({});
    });

    it('counts as the last word also when it changes more than once', () => {
      for (const [last, shown] of [['+draft/react=x', { x: ['bob'] }], ['+draft/unreact=x', {}]] as const) {
        const { chat, feed, c } = open();
        feed(':srv BATCH +h chathistory #c', said(1), ':srv BATCH -h');
        ask(chat, c, { kind: 'latest', from: null, gap: null });
        const other = last === '+draft/react=x' ? '+draft/unreact=x' : '+draft/react=x';
        // Before the answer begins, and within it.
        feed(change('r2', last), change('r3', other), ':srv BATCH +h chathistory #c', said(1), stored('r1', '+draft/react=x'), change('r4', last), ':srv BATCH -h');
        expect(reactions(c)).toEqual(shown);
      }
    });

    it('leaves the reactions of others, and what only the page knows', () => {
      const { chat, feed, c } = open();
      feed(':srv BATCH +h chathistory #c', said(1), ':srv BATCH -h');
      ask(chat, c, { kind: 'latest', from: null, gap: null });
      const carol = stored('r5', '+draft/react=x').replace(':bob!b@h', ':carol!c@h');
      feed(':srv BATCH +h chathistory #c', said(1), stored('r1', '+draft/react=x'), carol, stored('r6', '+draft/react=y'), change('r2', '+draft/unreact=x'), ':srv BATCH -h');
      expect(reactions(c)).toEqual({ x: ['carol'], y: ['bob'] });
    });

    it('does not come back under an old nick, nor with a later page', () => {
      const { chat, feed, c } = open();
      feed(':bob!b@h JOIN #c', ':srv BATCH +h chathistory #c', said(1), ':srv BATCH -h');
      ask(chat, c, { kind: 'latest', from: null, gap: null });
      feed(change('r2', '+draft/react=z'), ':bob!b@h NICK rob', ':srv BATCH +h chathistory #c', said(1), ':srv BATCH -h');
      expect(reactions(c)).toEqual({ z: ['rob'] });
      // What was answered before says nothing about the next page.
      ask(chat, c, { kind: 'latest', from: null, gap: null });
      feed(':srv BATCH +h chathistory #c', said(1), stored('r7', '+draft/react=z'), ':srv BATCH -h');
      expect(c.meanwhile).toEqual([]);
    });

    describe('by somebody who changes their nick', () => {
      const as = (nick: string, line: string) => line.replace(':bob!b@h', `:${nick}!b@h`);
      const nick = (from: string, to: string) => `@time=${formatTime(START + 6_000_000)} :${from}!b@h NICK ${to}`;
      /** The reactions after an answer with bob's, and `live` while it was coming. */
      const after = (live: string[], more: string[] = [], before: string[] = [':srv 353 me = #c :me bob carol', ':srv 366 me #c :End'], loaded = true) => {
        const { chat, feed, c } = open();
        feed(...before);
        if (loaded) feed(':srv BATCH +h chathistory #c', said(1), ':srv BATCH -h');
        ask(chat, c, { kind: 'latest', from: null, gap: null });
        feed(...live, ':srv BATCH +h chathistory #c', said(1), stored('r1', '+draft/react=x'), ...more, ':srv BATCH -h');
        expect([c.meanwhile, c.renames]).toEqual([[], []]);
        return { feed, c };
      };
      const back = (who: string, id = 'r2') => as(who, change(id, '+draft/unreact=x'));

      it('stays away, whichever comes first', () => {
        for (const loaded of [true, false]) {
          for (const live of [[nick('bob', 'rob'), back('rob')], [back('bob'), nick('bob', 'rob')], [nick('bob', 'rob'), nick('rob', 'rub'), back('rub')], [nick('bob', 'rob'), back('rob'), nick('rob', 'rub')], [nick('bob', 'BOB'), back('BOB')]]) {
            expect(reactions(after(live, [], undefined, loaded).c)).toEqual({});
          }
        }
      });

      it('can be taken back later, too', () => {
        const { feed, c } = after([nick('bob', 'rob')]);
        expect(reactions(c)).toEqual({ x: ['rob'] });
        feed(back('rob'));
        expect(reactions(c)).toEqual({});
      });

      it('is not mixed up with whoever has the old nick now', () => {
        // Carol is bob now: hers is newer than the change.
        const hers = stored('r9', '+draft/react=y').replace(formatTime(START + 5_000_000), formatTime(START + 7_000_000));
        const swap = [nick('bob', 'rob'), nick('carol', 'bob')];
        expect(reactions(after(swap, [hers]).c)).toEqual({ x: ['rob'], y: ['bob'] });
        // She takes back what she never set.
        expect(reactions(after([...swap, back('bob')]).c)).toEqual({ x: ['rob'] });
      });

      it('leaves what somebody else did under that nick before', () => {
        // This bob came later than we did, and has not reacted since.
        expect(reactions(after([nick('bob', 'rob'), back('rob')], [], [':bob!b@h JOIN #c']).c)).toEqual({ x: ['bob'] });
      });
    });

    it('is not kept without end for an answer that does not come', () => {
      const { chat, feed, c } = open();
      feed(':srv BATCH +h chathistory #c', said(1), ':srv BATCH -h');
      ask(chat, c, { kind: 'latest', from: null, gap: null });
      feed(':srv FAIL CHATHISTORY MESSAGE_ERROR LATEST #c :Failed');
      expect(c.historyFailed.peek()).toBe(true);
      for (let i = 0; i < 1100; i++) feed(change(`a${i}`, '+draft/react=x'), change(`b${i}`, '+draft/unreact=x'));
      expect(c.meanwhile).toHaveLength(2000);
      // The newest ones are kept: the answer can still come.
      feed(':srv BATCH +h chathistory #c', said(1), stored('r1', '+draft/react=x'), ':srv BATCH -h');
      expect(reactions(c)).toEqual({});
      expect(c.meanwhile).toEqual([]);
    });
  });

  it('is not asked for the log of the server, which goes on while it is read', () => {
    const { chat, feed } = withHistory(0);
    const { server } = chat;
    server.reading = true;
    for (let i = 0; i <= MAX_LINES; i++) feed(`:srv 371 me :info ${i}`);
    expect(server.newer.value).toBeNull();
    expect(server.lines.value).toHaveLength(MAX_LINES);
    expect(server.lines.value.at(-1)?.text).toBe(`info ${MAX_LINES}`);
  });

  it('can be read up to its first message, and down again', async () => {
    const { chat, c } = withHistory(3000);
    await settled();
    await toTheTop(chat, c);
    expect(texts(c)[0]).toBe('line 0');
    // The newest lines made room for the oldest.
    expect(texts(c).length).toBeLessThanOrEqual(MAX_LINES);
    expect(texts(c)).not.toContain('line 2999');
    for (let i = 0; i < 100 && c.newer.value; i++) {
      chat.loadNewer(c);
      await settled();
    }
    expect(c.newer.value).toBeNull();
    expect(texts(c).at(-1)).toBe('line 2999');
    const numbers = texts(c).map((text) => Number(text.slice(5)));
    expect(numbers.every((n, i) => i === 0 || n === numbers[i - 1]! + 1)).toBe(true);
  });

  it('goes on before a gap that was too big to close', async () => {
    const { chat, c, store } = withHistory(20);
    await settled();
    expect(c.historyDone.value).toBe(true);
    // A long absence.
    for (let i = 20; i < 1000; i++) store(`m${i}`, `:bob!b@h PRIVMSG #c :line ${i}`);
    chat.requestHistory(c);
    for (let i = 0; i < 30; i++) await settled();
    expect(texts(c)).not.toContain('line 19');
    await toTheTop(chat, c);
    expect(texts(c)[0]).toBe('line 0');
  });

  it('asks for nothing twice while nobody scrolls', async () => {
    const { chat, c, asked } = withHistory(3000);
    await settled();
    await toTheTop(chat, c);
    const before = asked.length;
    const host = document.createElement('div');
    document.body.append(host);
    const scope = new Scope();
    host.append(messagePane(scope, { chat, showEvents: () => true, markdown: () => false, canUpload: () => false, uploadTarget: () => null }, c));
    for (let i = 0; i < 20; i++) await settled();
    expect(asked.length).toBe(before);
    scope.dispose();
    host.remove();
  });

  it('keeps what arrives meanwhile for the way down, and jumps there at once', async () => {
    const { chat, c, feed, store } = withHistory(3000);
    await settled();
    await toTheTop(chat, c);
    store('new', ':bob!b@h PRIVMSG #c :just now');
    feed(`@msgid=new;time=${formatTime(START + 3000 * 1000)} :bob!b@h PRIVMSG #c :just now`);
    expect(texts(c)).not.toContain('just now');
    expect(c.newer.value).toHaveLength(1);
    chat.toLatest(c);
    await settled();
    expect(texts(c).at(-1)).toBe('just now');
    expect(c.newer.value).toBeNull();
    // From there the older ones can be loaded again.
    chat.loadOlder(c);
    await settled();
    expect(texts(c).length).toBe(100);
  });

  it('does not bring back what somebody wrote who is ignored since', async () => {
    const { chat, c, feed } = withHistory(3000);
    await settled();
    await toTheTop(chat, c);
    feed(`@msgid=new;time=${formatTime(START + 3000 * 1000)} :eve!e@h PRIVMSG #c :spam`);
    expect(c.newer.value).toHaveLength(1);
    chat.ignore('eve');
    chat.toLatest(c);
    await settled();
    expect(texts(c).at(-1)).toBe('line 2999');
  });

  it('does not take an older page that is still coming for the newest one', async () => {
    const { chat, c } = withHistory(3000);
    await settled();
    for (let i = 0; i < 12; i++) {
      chat.loadOlder(c);
      await settled();
    }
    chat.loadOlder(c);
    chat.toLatest(c);
    for (let i = 0; i < 3; i++) await settled();
    expect(texts(c).at(-1)).toBe('line 2999');
    // One page, and not two with a hole in between.
    expect(texts(c)).toHaveLength(50);
    expect(c.newer.value).toBeNull();
  });

  it('shows the end after a jump to the newest, whatever was scrolled meanwhile', async () => {
    const { chat, c } = withHistory(3000);
    await settled();
    await toTheTop(chat, c);
    const scope = new Scope();
    const host = document.createElement('div');
    document.body.append(host);
    host.append(messagePane(scope, { chat, showEvents: () => true, markdown: () => false, canUpload: () => false, uploadTarget: () => null }, c));
    const scroller = host.querySelector<HTMLElement>('.scroller')!;
    let top = 300;
    Object.defineProperties(scroller, {
      scrollHeight: { get: () => 1000 },
      clientHeight: { get: () => 200 },
      scrollTop: { get: () => top },
      scrollTo: { value: (to: { top: number }) => (top = Math.min(800, to.top)) },
    });
    scroller.dispatchEvent(new Event('scroll'));
    host.querySelector<HTMLElement>('.jump-latest')!.click();
    // The last of the user's own scrolling arrives after the click.
    top = 100;
    scroller.dispatchEvent(new Event('scroll'));
    for (let i = 0; i < 3; i++) await settled();
    expect(texts(c).at(-1)).toBe('line 2999');
    expect(top).toBe(800);
    scope.dispose();
    host.remove();
  });
});

describe('reactions and deletions in the history', () => {
  const reactions = (c: Buffer, id: string) => c.lines.value.find((l) => l.msgid === id)?.reactions;

  it('are there after loading, also when the message is on an older page', async () => {
    const fake = withHistory(130);
    fake.store('r1', '@+draft/react=👍;+draft/reply=m5 :ann!a@h TAGMSG #c');
    fake.store('r2', '@+draft/react=👍;+draft/reply=m129 :ann!a@h TAGMSG #c');
    fake.chat.requestHistory(fake.c);
    await settled();
    await settled();
    expect(reactions(fake.c, 'm129')).toEqual({ '👍': ['ann'] });
    await toTheTop(fake.chat, fake.c);
    expect(reactions(fake.c, 'm5')).toEqual({ '👍': ['ann'] });
  });

  it('stay when the newest page is loaded again', async () => {
    const { chat, c, feed, store } = withHistory(1200);
    store('r1', '@+draft/react=👍;+draft/reply=m1199 :ann!a@h TAGMSG #c');
    chat.requestHistory(c);
    await settled();
    await settled();
    const thumbs = { '👍': ['ann'] };
    expect(reactions(c, 'm1199')).toEqual(thumbs);
    for (let i = 0; i < 2; i++) {
      chat.toLatest(c);
      await settled();
      expect(reactions(c, 'm1199')).toEqual(thumbs);
    }
    // And on messages that waited while the user was reading further up.
    await toTheTop(chat, c);
    const at = formatTime(START + 5000 * 1000);
    store('new', ':bob!b@h PRIVMSG #c :just now', 5000);
    store('r2', '@+draft/react=👍;+draft/reply=new :ann!a@h TAGMSG #c', 5001);
    feed(`@msgid=new;time=${at} :bob!b@h PRIVMSG #c :just now`, '@msgid=r2;+draft/react=👍;+draft/reply=new :ann!a@h TAGMSG #c');
    chat.toLatest(c);
    await settled();
    expect(reactions(c, 'new')).toEqual(thumbs);
  });

  it('show a message deleted while this client was away as deleted', async () => {
    const { chat, c, stored } = withHistory(20);
    await settled();
    stored.splice(17, 1);
    // A reconnect.
    chat.requestHistory(c);
    await settled();
    expect(c.lines.value.find((l) => l.msgid === 'm17')?.redacted).toBe(true);
    expect(c.lines.value.filter((l) => l.redacted)).toHaveLength(1);
  });

  it('do not count events twice or as unread', async () => {
    const { c, store, chat } = withHistory(3);
    store('j1', ':ann!a@h JOIN #c');
    store('p1', ':ann!a@h PART #c :bye');
    await settled();
    chat.toLatest(c);
    await settled();
    expect(c.lines.value.filter((l) => l.kind === 'join' && l.nick === 'ann')).toHaveLength(1);
    expect(c.lines.value.filter((l) => l.kind === 'part')).toHaveLength(1);
    expect(c.members.value.has('ann')).toBe(false);
    expect(c.unread.value).toBe(0);
  });
});
