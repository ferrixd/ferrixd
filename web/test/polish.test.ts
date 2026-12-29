import { afterEach, describe, expect, it, vi } from 'vitest';

import { savedDraft } from '../src/drafts';
import { parseSearch, searchAttributes } from '../src/search';
import { isMessage } from '../src/state';
import { type AppOptions, appView } from '../src/ui/app';
import { completionsAt } from '../src/ui/complete';
import { Scope } from '../src/ui/dom';
import { matchRank } from '../src/ui/switcher';
import { fakeCalls, fakeChat } from './helpers';

const JOIN = [':me!u@h JOIN #rust', ':srv 353 me = #rust :@op me alice albert', ':srv 366 me #rust :End'];
let scope: Scope | undefined;

function open(extra: Partial<AppOptions> = {}) {
  scope?.dispose();
  const fake = fakeCalls();
  fake.chat.client.state.value = 'connected';
  const raw = fake.chat.client as unknown as { caps: Set<string> };
  raw.caps.add('soju.im/search');
  fake.feed(...JOIN);
  fake.chat.select('#rust');
  const buffer = fake.chat.active.peek() ? fake.chat.find('#rust')! : fake.chat.server;
  scope = new Scope();
  document.body.replaceChildren(appView(scope, { chat: fake.chat, calls: fake.calls, network: 'Test', canUpload: () => true, uploadTarget: () => null, logout: () => undefined, ...extra }));
  const input = () => document.querySelector<HTMLTextAreaElement>('.composer textarea')!;
  const type = (text: string) => {
    input().value = text;
    input().setSelectionRange(text.length, text.length);
    input().dispatchEvent(new Event('input', { bubbles: true }));
  };
  const key = (name: string, init: KeyboardEventInit = {}, on: EventTarget = input()) => on.dispatchEvent(new KeyboardEvent('keydown', { key: name, bubbles: true, cancelable: true, ...init }));
  return { ...fake, buffer, input, type, key };
}
const label = (line: string | undefined) => /label=([^; ]+)/.exec(line ?? '')?.[1];

afterEach(() => {
  scope?.dispose();
  scope = undefined;
  sessionStorage.clear();
  document.body.replaceChildren();
  vi.useRealTimers();
});

describe('messages on their way', () => {
  const failed = () => document.querySelector('.line.outgoing.failed');

  it('shows a message as being sent until its echo arrives', () => {
    const { sent, feed, type, key, buffer } = open();
    type('hello');
    key('Enter');
    expect(document.querySelector('.line.outgoing.sending .body')?.textContent).toBe('hello');
    const line = sent.find((l) => l.includes('PRIVMSG #rust'));
    feed(`@label=${label(line)};msgid=1 :me!u@h PRIVMSG #rust :hello`);
    expect(document.querySelector('.line.outgoing')).toBeNull();
    expect(buffer.lines.peek().at(-1)?.text).toBe('hello');
  });

  it('keeps a refused message with the reason, to try again, edit or discard', () => {
    const { sent, feed, type, key, input, chat } = open();
    type('hello');
    key('Enter');
    feed(`@label=${label(sent.find((l) => l.includes('PRIVMSG #rust')))} :srv 404 me #rust :Cannot send to channel`);
    expect(failed()?.textContent).toContain('Cannot send to channel');
    // Where it stands, not in a toast as well.
    expect(chat.toasts.peek()).toHaveLength(0);
    const button = (text: string) => [...document.querySelectorAll<HTMLButtonElement>('.outgoing-note button')].find((b) => b.textContent === text)!;
    button('Try again').click();
    expect(sent.filter((l) => l.includes('PRIVMSG #rust'))).toHaveLength(2);
    expect(failed()).toBeNull();
    feed(`@label=${label(sent.findLast((l) => l.includes('PRIVMSG #rust')))} :srv 404 me #rust :No`);
    button('Edit').click();
    expect(input().value).toBe('hello');
    expect(document.querySelector('.line.outgoing')).toBeNull();
  });

  it('says who may write where only people with an account do', () => {
    const { sent, feed, type, key, chat } = open();
    type('hello');
    key('Enter');
    const text = 'Only people with an account can write in #rust. Log in or create an account.';
    feed(`@label=${label(sent.find((l) => l.includes('PRIVMSG #rust')))} :srv 404 me #rust :Cannot send to channel (+M: you need an account)`);
    expect(failed()?.textContent).toContain(text);
    // Without a label it is a toast, as other errors.
    feed(':srv 404 me #rust :Cannot send to channel (+M: you need an account)');
    expect(chat.toasts.peek().at(-1)?.text).toBe(text);
    // Another mode, or a word that only looks like it, is something else.
    for (const other of ['Cannot send to channel (+m)', 'Cannot send to channel (+Mx)', '+M']) {
      feed(`:srv 404 me #rust :${other}`);
      expect(chat.toasts.peek().at(-1)?.text).toBe('You cannot write to #rust.');
    }
  });

  it('says that a channel takes no colors', () => {
    const { sent, feed, type, key, chat } = open();
    type('\x0304red');
    key('Enter');
    const text = '#rust takes no messages with colors. Send it without them.';
    feed(`@label=${label(sent.find((l) => l.includes('PRIVMSG #rust')))} :srv 404 me #rust :Cannot send to channel (+c: no color codes)`);
    expect(failed()?.textContent).toContain(text);
    // Without a label it is a toast, as other errors.
    feed(':srv 404 me #rust :Cannot send to channel (+c: no color codes)');
    expect(chat.toasts.peek().at(-1)?.text).toBe(text);
    // `+C` is another mode, and without a reason the letter can mean anything.
    for (const other of ['+C: no CTCP', '+c']) {
      feed(`:srv 404 me #rust :Cannot send to channel (${other})`);
      expect(chat.toasts.peek().at(-1)?.text).toBe('You cannot write to #rust.');
    }
  });

  it('says who may write to somebody who wants accounts only', () => {
    const { sent, feed, type, key, chat } = open();
    chat.openQuery('bob');
    type('hello');
    key('Enter');
    const text = 'bob takes private messages only from people with an account. Log in or create an account.';
    const line = ':srv 486 me bob :You need an account to send private messages to this user';
    feed(`@label=${label(sent.find((l) => l.includes('PRIVMSG bob')))} ${line}`);
    expect(failed()?.textContent).toContain(text);
    feed(line);
    expect(chat.toasts.peek().at(-1)?.text).toBe(text);
  });

  it('marks a message unconfirmed when the connection closes, and drops it when the history has it', () => {
    const { chat, feed, type, key, buffer } = open();
    type('did it go out?');
    key('Enter');
    chat.client.disconnect();
    expect(failed()?.textContent).toContain('may not have been sent');
    expect(buffer.outgoing.peek()[0]?.unconfirmed).toBe(true);
    const time = new Date().toISOString();
    feed(':srv BATCH +h chathistory #rust', `@batch=h;msgid=9;time=${time} :me!u@h PRIVMSG #rust :did it go out?`, ':srv BATCH -h');
    expect(failed()).toBeNull();
    expect(buffer.lines.peek().filter((l) => l.text === 'did it go out?')).toHaveLength(1);
  });

  it('gives up waiting for an answer that never comes', () => {
    vi.useFakeTimers();
    const { type, key } = open();
    type('hello');
    key('Enter');
    vi.advanceTimersByTime(31_000);
    expect(failed()).not.toBeNull();
  });

  const history = (...lines: string[]) => [':srv BATCH +h chathistory #rust', ...lines.map((l) => `@batch=h;${l}`), ':srv BATCH -h'];
  const now = () => new Date().toISOString();

  const parted = () => {
    const all = open();
    all.type(`/me ${'waves and '.repeat(120)}`.trim());
    return all;
  };
  const actions = (sent: string[]) => sent.filter((l) => l.includes('ACTION'));
  const body = (line: string) => line.slice(line.indexOf('\x01'));
  const echo = (line: string) => `@label=${label(line)};msgid=${label(line)} :me!u@h PRIVMSG #rust :${body(line)}`;

  it('sends only the parts again that got no answer', () => {
    vi.useFakeTimers();
    const { feed, sent, key } = parted();
    key('Enter');
    const parts = actions(sent);
    expect(parts.length).toBeGreaterThan(2);
    feed(echo(parts[0]!));
    vi.advanceTimersByTime(31_000);
    const again = [...document.querySelectorAll<HTMLButtonElement>('.outgoing-note button')].find((b) => b.textContent === 'Try again')!;
    again.click();
    expect(actions(sent).slice(parts.length).map(body)).toEqual(parts.slice(1).map(body));
    for (const line of actions(sent).slice(parts.length)) feed(echo(line));
    expect(document.querySelector('.line.outgoing')).toBeNull();
  });

  it('sends a last line that looks like a command again as it was', () => {
    vi.useFakeTimers();
    const { chat, feed, sent, buffer } = open();
    (chat.client as unknown as { caps: Set<string> }).caps.delete('draft/multiline');
    chat.say(buffer, 'one\n/me literal');
    const lines = () => sent.filter((l) => l.includes('PRIVMSG #rust'));
    feed(`@label=${label(lines()[0]!)};msgid=1 :me!u@h PRIVMSG #rust :one`);
    vi.advanceTimersByTime(31_000);
    expect(buffer.outgoing.peek()[0]?.text).toBe('/me literal');
    chat.retry(buffer, buffer.outgoing.peek()[0]!.id);
    expect(lines()).toHaveLength(3);
    expect(lines()[2]).toMatch(/PRIVMSG #rust :\/me literal\s*$/);
  });

  it('finds the lost part of a message in the history when another was refused', () => {
    const { chat, feed, sent, key, buffer } = parted();
    key('Enter');
    const parts = actions(sent);
    feed(`@label=${label(parts[0]!)} :srv 404 me #rust :Too fast`);
    chat.client.disconnect();
    expect(buffer.outgoing.peek()[0]).toMatchObject({ reason: 'Too fast', unconfirmed: true });
    feed(...history(...parts.slice(1).map((l, i) => `msgid=q${i};time=${now()} :me!u@h PRIVMSG #rust :${body(l)}`)));
    expect(buffer.outgoing.peek()[0]?.missing).toHaveLength(1);
    expect(buffer.outgoing.peek()[0]?.text).toBe(`/me ${body(parts[0]!).slice(8, -1)}`);
  });

  it('keeps only the rest of a long message when the connection closes between its parts', () => {
    vi.useFakeTimers();
    const { chat, feed, sent, key, buffer } = parted();
    const raw = chat.client as unknown as { outTokens: number; outStamp: number };
    raw.outTokens = 1;
    raw.outStamp = Date.now();
    key('Enter');
    expect(actions(sent)).toHaveLength(1);
    feed(echo(actions(sent)[0]!));
    chat.client.disconnect();
    const [row, ...more] = buffer.outgoing.peek();
    expect(more).toHaveLength(0);
    expect(row).toMatchObject({ state: 'failed', unconfirmed: true });
    expect(row!.text).toBe(`/me ${row!.missing.join('')}`);
    const first = body(actions(sent)[0]!).slice(8, -1);
    expect(`/me ${first}${row!.missing.join('')}`).toBe(`/me ${'waves and '.repeat(120)}`.trim());
  });

  it('does not take an earlier message with the same text for the lost one', () => {
    const { chat, feed, type, key, buffer } = open();
    const earlier = `msgid=1;time=${now()} :me!u@h PRIVMSG #rust :ok`;
    feed(`@${earlier}`);
    type('ok');
    key('Enter');
    chat.client.disconnect();
    feed(...history(earlier));
    expect(failed()).not.toBeNull();
    feed(...history(earlier, `msgid=2;time=${now()} :me!u@h PRIVMSG #rust :ok`));
    expect(failed()).toBeNull();
    expect(buffer.lines.peek().filter((l) => l.text === 'ok')).toHaveLength(2);
  });

  it('finds a long message in the history that went out in parts', () => {
    const { chat, feed, sent, type, key } = open();
    type(`/me ${'waves and '.repeat(120)}`.trim());
    key('Enter');
    const parts = sent.filter((l) => l.includes('ACTION'));
    expect(parts.length).toBeGreaterThan(1);
    chat.client.disconnect();
    const bodies = parts.map((l, i) => `msgid=p${i};time=${now()} :me!u@h PRIVMSG #rust :${l.slice(l.indexOf('\x01'))}`);
    feed(...history(...bodies.slice(0, 1)));
    expect(failed()).not.toBeNull();
    feed(...history(...bodies));
    expect(failed()).toBeNull();
  });

  it('waits for the answer from when the message goes out, and takes a late one', () => {
    vi.useFakeTimers();
    const { chat, feed, sent, type, key } = open();
    const raw = chat.client as unknown as { outTokens: number; outStamp: number };
    raw.outTokens = -20;
    raw.outStamp = Date.now();
    type('hello');
    key('Enter');
    const line = () => sent.find((l) => l.includes('PRIVMSG #rust'));
    expect(line()).toBeUndefined();
    while (!line()) vi.advanceTimersByTime(1000);
    vi.advanceTimersByTime(25_000);
    expect(failed()).toBeNull();
    vi.advanceTimersByTime(6000);
    expect(failed()).not.toBeNull();
    feed(`@label=${label(line())};msgid=1 :me!u@h PRIVMSG #rust :hello`);
    expect(document.querySelector('.line.outgoing')).toBeNull();
  });
});

describe('drafts', () => {
  it('come back after a reload of the tab', () => {
    vi.useFakeTimers();
    const first = open();
    first.type('half a thought');
    vi.advanceTimersByTime(500);
    expect(savedDraft('#rust')).toBe('half a thought');
    // Another page: nothing but the storage is left.
    const second = open();
    expect(second.input().value).toBe('half a thought');
    second.key('Enter');
    expect(savedDraft('#rust')).toBe('');
  });
});

describe('completion', () => {
  it('offers nicks, commands, channels and emoji', () => {
    const { chat, buffer } = open();
    const at = (text: string, tab = false) => completionsAt(chat, buffer, text, text.length, tab)?.items.map((i) => i.value);
    expect(at('@al')).toEqual(['albert: ', 'alice: ']);
    expect(at('hi @ali')).toEqual(['alice ']);
    // Without @ only when asked for with Tab; never oneself.
    expect(at('ali')).toBeUndefined();
    expect(at('ali', true)).toEqual(['alice: ']);
    expect(at('me', true)).toBeUndefined();
    expect(at('/jo')).toEqual(['/join ']);
    expect(at('see #ru')).toEqual(['#rust ']);
    expect(at('nice :rocket')?.[0]).toBe('🚀 ');
    // A time or an address is no emoji.
    expect(at('at 10:30')).toBeUndefined();
  });

  it('knows which commands the server offers', () => {
    const { chat, buffer, feed } = open();
    const at = (text: string) => completionsAt(chat, buffer, text, text.length)?.items.map((i) => i.value);
    const list = (id: string, changes: string) => {
      feed(`:irc.test BATCH +${id} obsidianirc/cmdslist`);
      for (const line of changes.split('|')) feed(`@batch=${id} :irc.test CMDSLIST ${line}`);
      feed(`:irc.test BATCH -${id}`);
    };
    // Not told: everything is offered, and nothing is known for /quote.
    expect(at('/sea')).toEqual(['/search ']);
    expect(at('/quote ki')).toBeUndefined();
    list('a', '+join +kick|+oper +privmsg +kill');
    expect(at('/sea')).toBeUndefined();
    expect(at('/jo')).toEqual(['/join ']);
    expect(at('/help')).toEqual(['/help']);
    expect(at('/quote ki')).toEqual(['KICK ', 'KILL ']);
    expect(at('/quote KICK ki')).toBeUndefined();
    list('b', '+search -kill');
    expect(at('/sea')).toEqual(['/search ']);
    expect(at('/raw ki')).toEqual(['KICK ']);
    // Without the capabilities, the list would go stale.
    for (const lost of ['CAP me DEL :obsidianirc/cmdslist', 'CAP me ACK :-batch']) {
      feed(`:irc.test ${lost}`);
      expect(at('/raw ki')).toBeUndefined();
      expect(at('/sea')).toEqual(['/search ']);
      list('c', '+join');
      expect(at('/raw j')).toEqual(['JOIN ']);
      expect(at('/raw ki')).toBeUndefined();
    }
    feed(':irc.test CAP me DEL :away-notify');
    expect(at('/raw j')).toEqual(['JOIN ']);
  });

  it('puts who spoke last first', () => {
    const { chat, buffer, feed } = open();
    feed('@msgid=1 :alice!u@h PRIVMSG #rust :hi');
    expect(completionsAt(chat, buffer, '@al', 3)?.items[0]?.label).toBe('alice');
  });

  it('is chosen with the keyboard and announced', () => {
    const { input, type, key, sent } = open();
    type('@al');
    const popup = document.querySelector<HTMLElement>('.complete')!;
    expect(popup.hidden).toBe(false);
    expect(input().getAttribute('aria-activedescendant')).toBe(popup.children[0]?.id);
    key('ArrowDown');
    key('Enter');
    expect(input().value).toBe('alice: ');
    expect(popup.hidden).toBe(true);
    // Nothing was sent by that Enter.
    expect(sent.some((l) => l.includes('PRIVMSG'))).toBe(false);
    type('@al');
    key('Escape');
    expect(popup.hidden).toBe(true);
    expect(input().value).toBe('@al');
  });

  it('closes when the caret goes elsewhere', () => {
    const { input, type, key } = open();
    type('@al');
    input().setSelectionRange(1, 1);
    key('Enter', { shiftKey: true });
    expect(document.querySelector<HTMLElement>('.complete')!.hidden).toBe(true);
    expect(input().value).toBe('@al');
  });

  it('lets Tab move on when there is nothing to complete', () => {
    const { type, key } = open();
    type('');
    expect(key('Tab')).toBe(true);
    type('zzz');
    expect(key('Tab')).toBe(true);
    type('ali');
    expect(key('Tab')).toBe(false);
  });
});

describe('switcher', () => {
  it('ranks names', () => {
    expect(matchRank('#rust', 'rust')).toBe(0);
    expect(matchRank('#rust-lang', 'rust')).toBe(1);
    expect(matchRank('#trust', '#rust')).toBe(2);
    expect(matchRank('#general', 'gnrl')).toBe(3);
    expect(matchRank('#rust', 'go')).toBeNull();
  });

  it('opens on Ctrl+K, unread first, and goes to the choice', () => {
    const { chat, feed, key } = open();
    feed(':me!u@h JOIN #go', '@msgid=1 :bob!u@h PRIVMSG me :psst');
    chat.select('#rust');
    key('k', { ctrlKey: true }, document);
    const input = document.querySelector<HTMLInputElement>('.switcher-input')!;
    const names = () => [...document.querySelectorAll('.switcher .option-name')].map((e) => e.textContent);
    expect(names()[0]).toBe('bob');
    input.value = 'go';
    input.dispatchEvent(new Event('input'));
    expect(names()).toContain('#go');
    key('Enter', {}, input);
    expect(chat.active.peek()).toBe('#go');
    expect(document.querySelector('.switcher')).toBeNull();
  });

  it('joins a channel that is not open', () => {
    const { sent, key } = open();
    key('k', { ctrlKey: true }, document);
    const input = document.querySelector<HTMLInputElement>('.switcher-input')!;
    input.value = 'lobby';
    input.dispatchEvent(new Event('input'));
    key('Enter', {}, input);
    expect(sent.some((l) => l.includes('JOIN #lobby'))).toBe(true);
  });
});

describe('search', () => {
  it('reads filters out of the text and escapes attributes', () => {
    expect(parseSearch('hello from:alice in:#rust world')).toEqual({ text: 'hello world', from: 'alice', in: '#rust' });
    expect(searchAttributes({ text: 'a b;c', in: '#rust' }, 5)).toBe('in=#rust;text=a\\sb\\:c;limit=5');
  });

  it('shows the matches, not as new messages, and jumps to one', async () => {
    const { sent, feed, key, buffer } = open();
    feed('@msgid=m1;time=2026-01-01T10:00:00.000Z :alice!u@h PRIVMSG #rust :the borrow checker', '@msgid=m2 :alice!u@h PRIVMSG #rust :other');
    const before = buffer.lines.peek().length;
    key('f', { ctrlKey: true, shiftKey: true }, document);
    const field = document.querySelector<HTMLInputElement>('#search-text')!;
    field.value = 'borrow';
    document.querySelector<HTMLFormElement>('.search form')!.dispatchEvent(new Event('submit', { cancelable: true }));
    await new Promise((r) => setTimeout(r));
    const line = sent.findLast((l) => l.includes('SEARCH'));
    expect(line).toContain('in=#rust;text=borrow;limit=50');
    feed(`@label=${label(line)} :srv BATCH +s soju.im/search`, '@batch=s;msgid=m1;time=2026-01-01T10:00:00.000Z :alice!u@h PRIVMSG #rust :the borrow checker', ':srv BATCH -s');
    await Promise.resolve();
    await new Promise((r) => setTimeout(r));
    expect(document.querySelector('.search mark')?.textContent).toBe('borrow');
    expect(buffer.lines.peek()).toHaveLength(before);
    document.querySelector<HTMLButtonElement>('.search .result')!.click();
    expect(document.querySelector('dialog.search')).toBeNull();
  });

  it('tells no answer from no match, and keeps a late one out of the conversation', async () => {
    vi.useFakeTimers();
    const { sent, feed, key, buffer } = open();
    const before = buffer.lines.peek().length;
    key('f', { ctrlKey: true, shiftKey: true }, document);
    document.querySelector<HTMLInputElement>('#search-text')!.value = 'borrow';
    document.querySelector<HTMLFormElement>('.search form')!.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.advanceTimersByTimeAsync(16_000);
    expect(document.querySelector('.search')?.textContent).toContain('The search failed');
    feed(`@label=${label(sent.findLast((l) => l.includes('SEARCH')))} :srv BATCH +s soju.im/search`, '@batch=s;msgid=m1 :alice!u@h PRIVMSG #rust :the borrow checker', ':srv BATCH -s');
    expect(buffer.lines.peek()).toHaveLength(before);
  });

  it('says so when the server cannot search', () => {
    const { chat, key } = open();
    (chat.client as unknown as { caps: Set<string> }).caps.delete('soju.im/search');
    key('f', { ctrlKey: true, shiftKey: true }, document);
    expect(document.querySelector('dialog.search')?.textContent).toContain('does not offer message search');
  });
});

describe('message list', () => {
  it('keeps the rows that stay when a message arrives', () => {
    const { feed } = open();
    feed('@msgid=1 :alice!u@h PRIVMSG #rust :one', '@msgid=2 :alice!u@h PRIVMSG #rust :two');
    const list = document.querySelector('.lines')!;
    const removed = vi.spyOn(list, 'replaceChildren');
    const rows = [...list.children];
    feed('@msgid=3 :alice!u@h PRIVMSG #rust :three');
    expect([...list.children].slice(0, rows.length)).toEqual(rows);
    expect(removed).not.toHaveBeenCalled();
  });

  it('is one Tab stop, with the arrow keys moving between messages', () => {
    const { feed, key } = open();
    feed('@msgid=1 :alice!u@h PRIVMSG #rust :one', '@msgid=2 :alice!u@h PRIVMSG #rust :two');
    const rows = () => [...document.querySelectorAll<HTMLElement>('.lines li[data-key]')];
    expect(rows().filter((r) => r.getAttribute('tabindex') === '0')).toHaveLength(1);
    rows().at(-1)!.focus();
    key('ArrowUp', {}, rows().at(-1)!);
    expect(document.activeElement).toBe(rows().at(-2));
    expect(rows().filter((r) => r.getAttribute('tabindex') === '0')).toEqual([rows().at(-2)]);
  });

  it('announces new messages, but not the history', () => {
    const { feed } = open();
    feed(':srv BATCH +x chathistory #rust', ':srv BATCH -x');
    const said = () => document.querySelector('.pane > [aria-live]')?.textContent;
    feed('@msgid=1 :alice!u@h PRIVMSG #rust :one');
    feed('@msgid=2 :alice!u@h PRIVMSG #rust :two');
    expect(said()).toBe('alice: two');
    feed(':srv BATCH +h chathistory #rust', '@batch=h;msgid=0;time=2020-01-01T00:00:00.000Z :alice!u@h PRIVMSG #rust :old', ':srv BATCH -h');
    expect(said()).toBe('alice: two');
  });

  it('announces the first message of an empty conversation', () => {
    const { chat, feed } = open();
    const query = chat.buffer('alice', 'query');
    chat.select('alice');
    feed(':srv BATCH +x chathistory alice', ':srv BATCH -x');
    expect(query.lines.peek()).toHaveLength(0);
    feed('@msgid=1 :alice!u@h PRIVMSG me :hello');
    expect(document.querySelector('.pane > [aria-live]')?.textContent).toBe('alice: hello');
  });

  it('folds a long message', () => {
    const { feed } = open();
    feed(`@msgid=1 :alice!u@h PRIVMSG #rust :${'word '.repeat(700)}`);
    const toggle = document.querySelector<HTMLButtonElement>('.fold')!;
    expect(toggle.getAttribute('aria-expanded')).toBe('false');
    toggle.click();
    expect(document.querySelector('.body.folded')).toBeNull();
    expect(toggle.textContent).toBe('Show less');
  });

  it('says what an empty conversation is', () => {
    const { feed } = open();
    feed(':srv BATCH +h chathistory #rust', ':srv BATCH -h');
    expect(document.querySelector('.empty-state')?.textContent).toContain('Nobody has written in #rust yet');
  });
});

describe('after a reconnect', () => {
  it('fetches page after page until the messages from before are reached', () => {
    const { chat, feed, sent } = fakeChat();
    feed(...JOIN, '@msgid=a0;time=2026-01-01T00:00:00.000Z :alice!u@h PRIVMSG #rust :old');
    chat.find('#rust')!.setLoading(false);
    feed(':me!u@h JOIN #rust');
    const page = (id: string, hour: number) => {
      feed(`:srv BATCH +${id} chathistory #rust`);
      for (let i = 0; i < 50; i++) feed(`@batch=${id};msgid=${id}${i};time=2026-01-01T${String(hour).padStart(2, '0')}:${String(i).padStart(2, '0')}:00.000Z :alice!u@h PRIVMSG #rust :${id} ${i}`);
      feed(`:srv BATCH -${id}`);
    };
    page('b', 5);
    expect(sent.at(-1)).toContain('CHATHISTORY BEFORE #rust msgid=b0');
    page('a', 0);
    // Reached (its first message is the one from before): no more.
    expect(sent.filter((l) => l.includes('CHATHISTORY BEFORE'))).toHaveLength(1);
  });

  it('repeats the request that failed', () => {
    const { chat, feed, sent } = fakeChat();
    const asked = () => sent.filter((l) => l.startsWith('CHATHISTORY'));
    feed(...JOIN, ':srv BATCH +h chathistory #rust', '@batch=h;msgid=old;time=2026-01-01T00:00:00.000Z :alice!u@h PRIVMSG #rust :old', ':srv BATCH -h');
    const buffer = chat.find('#rust')!;
    expect(buffer.historyDone.peek()).toBe(true);
    feed(':me!u@h JOIN #rust');
    buffer.setLoading('failed');
    const before = asked().length;
    chat.loadOlder(buffer);
    expect(asked()).toHaveLength(before + 1);
    expect(asked().at(-1)).toContain('LATEST #rust *');
    // The gap is still closed after it.
    feed(':srv BATCH +n chathistory #rust');
    for (let i = 0; i < 50; i++) feed(`@batch=n;msgid=n${i};time=2026-01-01T05:${String(i).padStart(2, '0')}:00.000Z :alice!u@h PRIVMSG #rust :new ${i}`);
    feed(':srv BATCH -n');
    expect(asked().at(-1)).toContain('BEFORE #rust msgid=n0');
    buffer.setLoading('failed');
    chat.loadOlder(buffer);
    expect(asked()).toHaveLength(before + 3);
    expect(asked().at(-1)).toContain('BEFORE #rust msgid=n0');
  });

  it('goes on until the very message from before, not only its moment', () => {
    const { chat, feed, sent } = fakeChat();
    const at = 'time=2026-01-01T00:00:00.000Z';
    feed(...JOIN, `@msgid=old;${at} :alice!u@h PRIVMSG #rust :old`);
    chat.requestHistory(chat.find('#rust')!);
    const page = (...ids: string[]) => feed(':srv BATCH +h chathistory #rust', ...ids.map((id) => `@batch=h;msgid=${id};${at} :alice!u@h PRIVMSG #rust :${id}`), ':srv BATCH -h');
    const many = (name: string, n: number) => Array.from({ length: n }, (_, i) => `${name}${i}`);
    page(...many('b', 50));
    expect(sent.at(-1)).toContain('BEFORE #rust msgid=b0');
    page('old', ...many('a', 49));
    expect(sent.filter((l) => l.includes('CHATHISTORY BEFORE'))).toHaveLength(1);
    expect(chat.find('#rust')!.lines.peek().filter((l) => isMessage(l.kind)).map((l) => l.text)).toEqual(['old', ...many('a', 49), ...many('b', 50)]);
  });

  it('puts what was missed after what was there, also in the same millisecond', () => {
    const { chat, feed } = fakeChat();
    const said = (id: string) => `msgid=${id};time=2026-01-01T00:00:00.000Z :alice!u@h PRIVMSG #rust :${id}`;
    feed(...JOIN, `@${said('a')}`);
    const texts = () => chat.find('#rust')!.lines.peek().filter((l) => isMessage(l.kind)).map((l) => l.text);
    chat.requestHistory(chat.find('#rust')!);
    feed(':srv BATCH +h chathistory #rust', `@batch=h;${said('a')}`, `@batch=h;${said('b')}`, ':srv BATCH -h');
    expect(texts()).toEqual(['a', 'b']);
    chat.requestHistory(chat.find('#rust')!);
    feed(':srv BATCH +h chathistory #rust', `@batch=h;${said('c')}`, ':srv BATCH -h');
    expect(texts()).toEqual(['a', 'b', 'c']);
  });

  it('does not load for ever', () => {
    const { chat, feed } = fakeChat();
    chat.client.state.value = 'connected';
    feed(...JOIN);
    const buffer = chat.find('#rust')!;
    buffer.setLoading(true);
    chat.client.disconnect();
    expect(buffer.loadingHistory.peek()).toBe(false);
  });
});

describe('shell', () => {
  it('lists the shortcuts and finds a setting', () => {
    const { key } = open();
    key('/', { ctrlKey: true }, document);
    expect(document.querySelectorAll('.shortcuts dt').length).toBeGreaterThan(10);
    document.querySelector<HTMLButtonElement>('.shortcuts .icon-button')!.click();
    key(',', { ctrlKey: true }, document);
    const field = document.querySelector<HTMLInputElement>('#settings-search')!;
    field.value = 'theme';
    field.dispatchEvent(new Event('input'));
    key('Enter', {}, field);
    expect(document.querySelector('#settings-tab-appearance')?.getAttribute('aria-selected')).toBe('true');
    expect((document.activeElement as HTMLInputElement | null)?.name).toBe('theme');
  });

  it('greets a newcomer until they are somewhere', () => {
    const { chat, calls, feed } = fakeCalls();
    scope = new Scope();
    document.body.replaceChildren(appView(scope, { chat, calls, network: 'Test', canUpload: () => true, uploadTarget: () => null, logout: () => undefined }));
    const welcome = document.querySelector<HTMLElement>('.welcome')!;
    expect(welcome.hidden).toBe(false);
    feed(...JOIN);
    chat.select('#rust');
    expect(welcome.hidden).toBe(true);
  });

  it('names unread counts for screen readers', () => {
    const { feed, chat } = open();
    feed(':me!u@h JOIN #go');
    chat.select('#rust');
    feed('@msgid=1 :bob!u@h PRIVMSG #go :me: look');
    const button = [...document.querySelectorAll('.buffer')].find((b) => b.textContent?.includes('#go'));
    expect(button?.querySelector('.sr-only')?.textContent).toBe(', 1 unread, 1 mentioning you');
  });

  it('keeps errors apart from notices and lets both be closed', () => {
    const { chat } = open();
    chat.toast('fine');
    chat.toast('broken', 'error');
    expect(document.querySelector('.toasts [role=alert]')?.textContent).toBe('broken');
    document.querySelector<HTMLButtonElement>('.toast.error button')!.click();
    expect(chat.toasts.peek().map((x) => x.text)).toEqual(['fine']);
  });
});

describe('history pages', () => {
  it('puts an older page first, even when everything was said in the same millisecond', () => {
    const { chat, feed } = fakeChat();
    feed(':me!u@h JOIN #c');
    const page = (from: number) => {
      feed(':srv BATCH +h chathistory #c');
      for (let i = from; i < from + 50; i++) feed(`@batch=h;time=2026-01-01T00:00:00.000Z;msgid=m${i} :bob!u@h PRIVMSG #c :straw ${i}`);
      feed(':srv BATCH -h');
    };
    page(100);
    page(50);
    page(0);
    const texts = chat.find('#c')!.lines.peek().filter((l) => isMessage(l.kind)).map((l) => l.text);
    expect(texts).toEqual(Array.from({ length: 150 }, (_, i) => `straw ${i}`));
  });

  it('keeps new messages of the same millisecond in order while they are being read', () => {
    const { chat, feed } = fakeChat();
    feed(':me!u@h JOIN #c');
    chat.select('#c');
    for (const text of ['one', 'two', 'three']) feed(`@time=2026-01-01T00:00:00.000Z;msgid=${text} :bob!u@h PRIVMSG #c :${text}`);
    expect(chat.find('#c')!.lines.peek().filter((l) => isMessage(l.kind)).map((l) => l.text)).toEqual(['one', 'two', 'three']);
  });
});

describe('joining', () => {
  it('keeps a channel asked for while still connecting', () => {
    const { chat, feed, sent } = fakeChat();
    chat.client.state.value = 'connecting';
    chat.join('#early', 'key');
    expect(sent.some((l) => l.startsWith('JOIN'))).toBe(false);
    chat.client.state.value = 'connected';
    feed(':srv 001 me :Welcome');
    expect(sent).toContain('JOIN #early key');
    sent.length = 0;
    feed(':srv 001 me :Welcome');
    expect(sent.some((l) => l.includes('#early'))).toBe(false);
  });
});
