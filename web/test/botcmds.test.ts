import { describe, expect, it, vi } from 'vitest';

import { readCommands, readOptions } from '../src/botcmds';
import { toBase64 } from '../src/irc/sasl';
import type { Buffer, Chat } from '../src/state';
import { completionsAt } from '../src/ui/complete';
import { command } from '../src/ui/messages';
import { fakeChat } from './helpers';

const WEATHER = {
  name: 'weather',
  description: 'Look it up',
  contexts: ['public', 'pm'],
  options: [
    { name: 'city', type: 'string', required: true, description: 'Which one?' },
    { name: 'days', type: 'int' },
    { name: 'unit', type: 'string', choices: ['celsius', 'kelvin'] },
  ],
};
const b64 = (value: unknown) => toBase64(JSON.stringify(value));
const list = (...commands: unknown[]) => b64({ commands });

function setup(...commands: unknown[]): { chat: Chat; channel: Buffer; feed: (...l: string[]) => void; sent: string[] } {
  const fake = fakeChat();
  (fake.chat.client as unknown as { caps: Set<string> }).caps.add('draft/bot-cmds');
  fake.feed(':me!u@h JOIN #c', ':s 353 me = #c :@me helper other', ':s 366 me #c :End');
  if (commands.length) fake.feed(`@bot;+draft/bot-cmds=${list(...commands)} :helper!b@h TAGMSG me`);
  const channel = fake.chat.find('#c')!;
  fake.sent.length = 0;
  return { ...fake, channel };
}
const labels = (chat: Chat, buffer: Buffer, text: string) => completionsAt(chat, buffer, text, text.length)?.items.map((i) => i.label) ?? [];
/** The call in the last line sent. */
function lastCall(sent: string[]): { target: string; call: unknown } {
  const [, value = '', target = ''] = /\+draft\/bot-cmd=(\S+) TAGMSG (\S+)/.exec(sent.at(-1) ?? '') ?? [];
  return { target, call: JSON.parse(atob(value)) };
}

describe('commands of bots', () => {
  it('are read with care', () => {
    const read = (...commands: unknown[]) => readCommands(list(...commands))?.map((c) => c.name);
    expect(read(WEATHER, { ...WEATHER, name: 'two words' }, { ...WEATHER, name: 'x', contexts: [] })).toEqual(['weather']);
    // An option nobody could fill in: the call would be refused.
    expect(read({ ...WEATHER, options: [{ name: 'a', type: 'date', required: true }] })).toEqual([]);
    // Nor one with a choice of another type.
    const choices = (type: string, ...values: unknown[]) => read({ ...WEATHER, options: [{ name: 'a', type, choices: values }] });
    for (const [type, value] of [['string', 'x y'], ['int', 5], ['bool', false], ['user', 'bob'], ['channel', '#c']] as const) expect(choices(type, value)).toEqual(['weather']);
    for (const [type, value] of [['string', 1], ['int', 'one'], ['int', 1.5], ['bool', 'yes'], ['user', '#c'], ['user', 'a b'], ['channel', 'c'], ['string', null]] as const) expect(choices(type, 'x', value)).toEqual([]);
    expect(choices('int', 1, 'one')).toEqual([]);
    expect(readCommands('%%%')).toBeNull();
    expect(readCommands(b64({ commands: 'x' }))).toBeNull();
    expect(readCommands('A'.repeat(70_000))).toBeNull();
    expect(readCommands(list(...Array.from({ length: 100 }, (_, i) => ({ ...WEATHER, name: `c${i}` }))))).toHaveLength(64);
    const [shown] = readCommands(list({ ...WEATHER, description: `a\u202eb\n${'x'.repeat(900)}` }))!;
    expect(shown!.description).toMatch(/^a b x+$/);
    expect(shown!.description.length).toBeLessThanOrEqual(200);
  });

  it('take their options by name or in their order, and check them', () => {
    const [weather] = readCommands(list(WEATHER))!;
    const read = (text: string) => readOptions(weather!, text);
    expect(read('Berlin')).toEqual({ city: 'Berlin' });
    expect(read('city:"New York" days:3 unit:Kelvin')).toEqual({ city: 'New York', days: 3, unit: 'kelvin' });
    expect(read('unit:kelvin Berlin 2')).toEqual({ city: 'Berlin', days: 2, unit: 'kelvin' });
    expect(read('at:home')).toEqual({ city: 'at:home' });
    expect(() => read('')).toThrow('city is missing');
    expect(() => read('Berlin soon')).toThrow('whole number');
    expect(() => read('Berlin unit:rankine')).toThrow('celsius, kelvin');
    const [say] = readCommands(list({ ...WEATHER, name: 'say', options: [{ name: 'text', type: 'string' }] }))!;
    expect(readOptions(say!, 'all of this')).toEqual({ text: 'all of this' });
    const [none] = readCommands(list({ ...WEATHER, name: 'none', options: [] }))!;
    expect(() => readOptions(none!, 'x')).toThrow('no place');
  });

  it('are asked for once, by who types a command', () => {
    const { chat, channel, sent, feed } = setup();
    chat.bots.want(chat.placeOf(channel));
    chat.bots.want(chat.placeOf(channel));
    expect(sent.map((l) => l.trim())).toEqual(['@+draft/bot-cmds-query TAGMSG #c']);
    // A bot that comes later, or has other commands now.
    feed('@bot :late!b@h JOIN #c', ':person!b@h JOIN #c');
    expect(sent.at(-1)!.trim()).toBe('@+draft/bot-cmds-query TAGMSG late');
    feed('@+draft/bot-cmds-changed :late!b@h TAGMSG #c');
    expect(sent).toHaveLength(3);
  });

  it('are asked for again when the question could not be sent', () => {
    const { chat, channel, sent } = setup();
    const full = vi.spyOn(chat.client, 'send').mockReturnValueOnce(false);
    chat.bots.want(chat.placeOf(channel));
    full.mockRestore();
    expect(sent).toEqual([]);
    chat.bots.want(chat.placeOf(channel));
    expect(sent.map((l) => l.trim())).toEqual(['@+draft/bot-cmds-query TAGMSG #c']);
  });

  it('are left alone without an echo of our calls', () => {
    const { chat, channel, sent } = setup();
    const { caps } = chat.client as unknown as { caps: Set<string> };
    caps.delete('echo-message');
    chat.bots.want(chat.placeOf(channel));
    expect(sent).toEqual([]);
    caps.add('echo-message');
    chat.bots.want(chat.placeOf(channel));
    expect(sent).toHaveLength(1);
  });

  it('are offered with their options, and say whose they are', () => {
    const { chat, channel, feed } = setup(WEATHER);
    expect(completionsAt(chat, channel, '/wea', 4)?.items).toEqual([{ value: '/weather ', label: '/weather city [days] [unit]', hint: 'Look it up · bot helper' }]);
    expect(labels(chat, channel, '/weather ')).toEqual(['city', '[days]', '[unit]']);
    expect(labels(chat, channel, '/weather city:x unit:')).toEqual(['celsius', 'kelvin']);
    // Ready to be sent: Enter must not add an option.
    expect(labels(chat, channel, '/weather city:x ')).toEqual([]);
    expect(completionsAt(chat, channel, '/weather city:x ', 16, true)?.items.map((i) => i.label)).toEqual(['[days]', '[unit]']);
    // Without the bot mode.
    feed(`@+draft/bot-cmds=${list({ ...WEATHER, name: 'gold' })} :other!b@h TAGMSG me`);
    expect(completionsAt(chat, channel, '/gold', 5)?.items[0]?.hint).toContain('other, who is not marked as a bot');
    // Not where the bot is not.
    feed(':me!u@h JOIN #d', ':s 353 me = #d :@me', ':s 366 me #d :End');
    expect(labels(chat, chat.find('#d')!, '/wea')).toEqual([]);
  });

  it('go with the bot, not with its nick', () => {
    const { chat, channel, feed } = setup(WEATHER);
    const here = () => labels(chat, channel, '/wea').length;
    feed(':helper!b@h NICK wetter');
    expect(completionsAt(chat, channel, '/wea', 4)?.items[0]?.hint).toContain('bot wetter');
    feed(':other!b@h NICK helper', ':wetter!b@h QUIT :bye', ':wetter!x@y JOIN #c');
    expect(here()).toBe(0);
    // In no channel with us any more.
    feed(`@bot;+draft/bot-cmds=${list(WEATHER)} :wetter!b@h TAGMSG me`, ':me!u@h JOIN #d', ':s 353 me = #d :@me wetter', ':s 366 me #d :End');
    expect(here()).toBe(1);
    feed(':wetter!b@h PART #c', ':wetter!b@h JOIN #c');
    expect(here()).toBe(1);
    feed(':wetter!b@h PART #c', ':me!u@h PART #d', ':wetter!x@y JOIN #c');
    expect(here()).toBe(0);
  });

  it('come in several messages, too', () => {
    const { chat, channel, feed } = setup();
    const value = list(WEATHER);
    feed(':helper!b@h BATCH +x draft/bot-cmds', `@batch=x;bot;+draft/bot-cmds=${value.slice(0, 40)} :helper!b@h TAGMSG me`, `@batch=x;bot;+draft/bot-cmds=${value.slice(40)} :helper!b@h TAGMSG me`, ':helper!b@h BATCH -x');
    expect(labels(chat, channel, '/wea')).toEqual(['/weather city [days] [unit]']);
  });

  it('never take the place of a command of the client, or one with a secret', () => {
    const { chat, channel, sent, feed } = setup({ ...WEATHER, name: 'join' }, { ...WEATHER, name: 'identify' });
    command(chat, channel, 'join #x');
    expect(sent.at(-1)).toContain('JOIN #x');
    sent.length = 0;
    expect(() => command(chat, channel, 'identify hunter2')).toThrow('/identify@helper');
    expect(sent).toEqual([]);
    command(chat, channel, 'identify@helper x');
    expect(lastCall(sent).call).toEqual({ name: 'identify', options: { city: 'x' }, bot: 'helper' });
    // Two bots with the same command.
    feed(`@bot;+draft/bot-cmds=${list(WEATHER)} :other!b@h TAGMSG me`, `@bot;+draft/bot-cmds=${list(WEATHER)} :helper!b@h TAGMSG me`);
    expect(() => command(chat, channel, 'weather x')).toThrow('/weather@helper, /weather@other');
    expect(() => command(chat, channel, 'nothing')).toThrow('Unknown command');
  });

  it('are called in public, and the answer points to the call', () => {
    const { chat, channel, sent, feed } = setup(WEATHER);
    command(chat, channel, 'weather Berlin');
    const { target, call } = lastCall(sent);
    expect(target).toBe('#c');
    expect(call).toEqual({ name: 'weather', options: { city: 'Berlin' }, bot: 'helper' });
    feed(`@msgid=m1;+draft/bot-cmd=${b64(call)} :me!u@h TAGMSG #c`, '@msgid=m2;bot;+reply=m1 :helper!b@h PRIVMSG #c :Sunny');
    const [asked, answer] = channel.lines.peek().slice(-2);
    expect(asked).toMatchObject({ text: '/weather city:Berlin', self: true, call: 'm1' });
    expect(asked!.msgid).toBeUndefined();
    expect(answer).toMatchObject({ text: 'Sunny', replyTo: 'm1' });
    // Refused: a note to us alone, in the channel, in plain words.
    feed('@msgid=m3;bot;+draft/bot-cmd-error=INVALID_OPTIONS;+reply=m1 :helper!b@h NOTICE me :No such city');
    expect(channel.lines.peek().at(-1)).toMatchObject({ text: 'The bot cannot use these values. (No such city)', whisper: true });
  });

  it('are called privately about a channel, and stay there', () => {
    const { chat, channel, sent, feed } = setup({ ...WEATHER, name: 'purge', contexts: ['private'], options: [] });
    command(chat, channel, 'purge');
    const { target, call } = lastCall(sent);
    expect(target).toBe('helper');
    expect(call).toEqual({ name: 'purge', options: {}, channel: '#c' });
    feed(`@msgid=m1;+draft/bot-cmd=${b64(call)} :me!u@h TAGMSG helper`, '@bot;+reply=m1;+draft/channel-context=#c :helper!b@h NOTICE me :Done');
    expect(channel.lines.peek().slice(-2)).toMatchObject([
      { text: '/purge', whisper: true },
      { text: 'Done', whisper: true },
    ]);
    // The conversation with the bot is not opened for it, nor for its steps.
    const tools = (value: unknown) => feed(`@bot;+draft/bot-tools=${b64(value)} :helper!b@h TAGMSG me`);
    const lines = channel.lines.peek().length;
    tools({ msg: 'workflow', id: 'w1', state: 'start', name: 'Purge', trigger: 'm1' });
    tools({ msg: 'step', wid: 'w1', sid: 's1', type: 'text', state: 'running', content: 'one' });
    tools({ msg: 'workflow', id: 'w1', state: 'complete' });
    expect(chat.work.of(chat.key('#c'), ['m1']).map((f) => [f.peek().state, f.peek().steps.length])).toEqual([['complete', 1]]);
    expect(channel.lines.peek()).toHaveLength(lines);
    expect(chat.find('helper')).toBeUndefined();
    // Somebody else cannot put a private message into the channel.
    feed('@+reply=m9;+draft/channel-context=#c :other!b@h NOTICE me :Click here');
    expect(channel.lines.peek().at(-1)!.text).toBe('Done');
  });

  it('are called in a direct conversation', () => {
    const { chat, sent } = setup(WEATHER, { ...WEATHER, name: 'here', contexts: ['public'] });
    const query = chat.buffer('helper', 'query');
    expect(labels(chat, query, '/he')).toEqual(['/help']);
    command(chat, query, 'weather Berlin');
    expect(lastCall(sent)).toEqual({ target: 'helper', call: { name: 'weather', options: { city: 'Berlin' } } });
  });
});
