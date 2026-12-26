import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { toBase64 } from '../src/irc/sasl';
import { Scope } from '../src/ui/dom';
import { stepsOf } from '../src/ui/steps';
import { fakeChat } from './helpers';

const b64 = (value: unknown) => toBase64(JSON.stringify(value));
const start = { msg: 'workflow', id: 'w1', state: 'start', name: 'Research', trigger: 'm1', features: ['interactive', 'approval'] };
const step = { msg: 'step', wid: 'w1', sid: 's1', type: 'tool-call', state: 'pending-approval', tool: 'shell', content: { cmd: 'ls -l' } };

function setup(asker = 'me', mine = '') {
  const fake = fakeChat();
  fake.feed(':me!u@h JOIN #c', `:s 353 me = #c :${mine}me helper other`, ':s 366 me #c :End', `@msgid=m1 :${asker}!u@h PRIVMSG #c :helper: do it`);
  const channel = fake.chat.find('#c')!;
  const says = (value: unknown, nick = 'helper', target = '#c') => fake.feed(`@bot;+draft/bot-tools=${b64(value)} :${nick}!b@h TAGMSG ${target}`);
  const show = (at = 0) => {
    const el = stepsOf(new Scope(), fake.chat, channel, channel.lines.peek().filter((l) => l.kind === 'privmsg' || l.work)[at]!);
    document.body.replaceChildren(el);
    return el;
  };
  const button = (el: HTMLElement, name: string) => [...el.querySelectorAll('button')].find((b) => b.textContent?.trim() === name && !b.closest('[hidden]') && !b.hidden);
  fake.sent.length = 0;
  return { ...fake, channel, says, show, button };
}
/** What the last line sent tells the bot. */
function told(sent: string[]): { target: string; action: unknown } {
  const [, value = '', target = ''] = /\+draft\/bot-tools=(\S+) TAGMSG (\S+)/.exec(sent.at(-1) ?? '') ?? [];
  return { target, action: value && JSON.parse(atob(value)) };
}

describe('the steps of a bot', () => {
  it('stand folded under the message that started them', () => {
    const { says, show, channel } = setup();
    says(start);
    says({ ...step, state: 'running' });
    const el = show();
    const details = el.querySelector('details')!;
    expect(details.open).toBe(false);
    expect(details.querySelector('summary')!.textContent).toBe('helper Research · 1 step · working');
    expect(details.querySelector('pre')!.textContent).toBe('{\n  "cmd": "ls -l"\n}');
    // What comes later changes what is shown.
    says({ ...step, state: 'complete', content: undefined });
    says({ msg: 'step', wid: 'w1', sid: 's2', type: 'text', state: 'running', content: 'one ' });
    says({ msg: 'step', wid: 'w1', sid: 's2', type: 'text', state: 'complete', content: 'two' });
    expect([...details.querySelectorAll('pre')].map((p) => p.textContent)).toEqual(['{\n  "cmd": "ls -l"\n}', 'one two']);
    expect(details.textContent).toContain('2 steps · working');
    // No line of their own.
    expect(channel.lines.peek().filter((l) => l.kind !== 'join')).toHaveLength(1);
  });

  it('end with the answer', () => {
    const { says, show, feed, channel } = setup();
    says(start);
    const el = show();
    feed(`@bot;+reply=m1;+draft/bot-tools=${b64({ msg: 'workflow', id: 'w1', state: 'complete' })} :helper!b@h PRIVMSG #c :Here it is`);
    expect(el.querySelector('summary')!.textContent).toContain('done');
    expect(el.querySelector('form')!.hidden).toBe(true);
    expect(channel.lines.peek().at(-1)!.text).toBe('Here it is');
    // It is over: nothing brings it back.
    says({ msg: 'workflow', id: 'w1', state: 'running' });
    expect(el.querySelector('summary')!.textContent).toContain('done');
  });

  it('get a line of their own when nothing here started them', () => {
    const { says, show, channel } = setup();
    says({ ...start, trigger: 'unknown' });
    const line = channel.lines.peek().at(-1)!;
    expect(line).toMatchObject({ kind: 'action', nick: 'helper', text: 'is working' });
    expect(line.msgid).toBeUndefined();
    expect(show(1).querySelector('summary')!.textContent).toContain('Research');
    // It is not mine because it stands alone.
    expect(show(1).querySelector('form')!.hidden).toBe(true);
  });

  it('let the one who asked decide', () => {
    const { says, show, button, sent } = setup();
    says(start);
    says(step);
    const el = show();
    expect(el.querySelector('details')!.open).toBe(true);
    button(el, 'Allow')!.click();
    expect(told(sent)).toEqual({ target: 'helper', action: { msg: 'action', action: 'approve', target: 's1' } });
    button(el, 'Refuse')!.click();
    expect(told(sent).action).toMatchObject({ action: 'reject', target: 's1' });
    button(el, 'Stop')!.click();
    expect(told(sent).action).toEqual({ msg: 'action', action: 'cancel', target: 'w1' });
    const field = el.querySelector('input')!;
    field.value = 'use the other one';
    field.form!.requestSubmit();
    expect(told(sent).action).toMatchObject({ action: 'input', target: 'w1', content: 'use the other one' });
    expect(field.value).toBe('');
    // The server counts bytes.
    const [sentBefore, long] = [sent.length, 'ä'.repeat(501)];
    field.value = long;
    field.form!.requestSubmit();
    expect(sent).toHaveLength(sentBefore);
    expect(field.value).toBe(long);
    field.value = long.slice(1);
    field.form!.requestSubmit();
    expect(sent).toHaveLength(sentBefore + 1);
    // Decided: there is nothing to decide any more.
    says({ ...step, state: 'running' });
    expect(button(el, 'Allow')).toBeUndefined();
  });

  it('offer nothing the bot did not offer, and nothing to others', () => {
    const mine = setup();
    mine.says({ ...start, features: [] });
    mine.says({ ...step, state: 'running' });
    const el = mine.show();
    expect(mine.button(el, 'Stop')).toBeUndefined();
    expect(el.querySelector('form')!.hidden).toBe(true);

    const watching = setup('other');
    watching.says(start);
    watching.says(step);
    const seen = watching.show();
    for (const name of ['Allow', 'Refuse', 'Stop', 'Send']) expect(watching.button(seen, name)).toBeUndefined();
    expect(seen.querySelector('details')!.open).toBe(false);

    const operator = setup('other', '@');
    operator.says(start);
    operator.says(step);
    const run = operator.show();
    expect(operator.button(run, 'Allow')).toBeDefined();
    expect(operator.button(run, 'Stop')).toBeDefined();
    expect(run.querySelector('form')!.hidden).toBe(true);
  });

  it('belong to the bot and the place they come from', () => {
    const { says, show, chat, feed } = setup();
    says(start);
    says({ msg: 'workflow', id: 'w1', state: 'failed' }, 'other');
    says({ ...step, sid: 'fake' }, 'other');
    expect(show().textContent).toContain('working');
    // In another conversation it is not about this message.
    says({ ...start, id: 'w2' }, 'helper', 'me');
    expect(show().querySelectorAll('details')).toHaveLength(1);
    feed(`@+draft/bot-tools=${b64({ ...start, id: 'w3' })} :other!b@h TAGMSG #c`);
    expect(show().textContent).toContain('other is not marked as a bot.');
    // My own signals come back, and are no message.
    feed(`@+draft/bot-tools=${b64({ msg: 'action', action: 'cancel', target: 'w1' })} :me!u@h TAGMSG helper2`);
    expect(chat.find('helper2')).toBeUndefined();
  });

  it('are read with care and limited', () => {
    const { says, show, feed } = setup();
    says(start);
    feed('@+draft/bot-tools=%%% :helper!b@h TAGMSG #c', `@+draft/bot-tools=${b64([1])} :helper!b@h TAGMSG #c`);
    says({ ...step, type: 'magic' });
    says({ ...step, state: 'running', label: 'a\u202eb', content: '<img src=x>\u202e' });
    for (let i = 0; i < 150; i++) says({ ...step, state: 'running', sid: `x${i}` });
    says({ msg: 'step', wid: 'w1', sid: 's1', type: 'text', state: 'running', content: 'y'.repeat(2000) });
    const el = show();
    expect(el.querySelectorAll('li')).toHaveLength(100);
    expect(el.querySelector('img')).toBeNull();
    expect(el.textContent).not.toContain('\u202e');
  });

  describe('of a bot that went silent', () => {
    beforeEach(() => void vi.useFakeTimers());
    afterEach(() => void vi.useRealTimers());
    it('do not work forever', () => {
      const { says, show } = setup();
      says(start);
      const el = show();
      vi.advanceTimersByTime(9 * 60_000);
      says({ ...step, state: 'running' });
      vi.advanceTimersByTime(9 * 60_000);
      expect(el.textContent).toContain('working');
      vi.advanceTimersByTime(60_000);
      expect(el.textContent).toContain('no longer heard of');
      says({ ...step, state: 'complete' });
      expect(el.querySelector('summary')!.textContent).toContain('working');
    });
  });
});
