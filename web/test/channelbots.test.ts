import { describe, expect, it, vi } from 'vitest';

import { channelBots, readBotNews } from '../src/channelbots';
import { parse } from '../src/irc/message';
import { toBase64 } from '../src/irc/sasl';
import { command } from '../src/ui/messages';
import { Scope } from '../src/ui/dom';
import { botSection } from '../src/ui/channel-bots';
import { fakeChat } from './helpers';

const WEATHER = { name: 'weather', description: 'Look it up', contexts: ['public', 'pm'], options: [] };
const info = (value: unknown) => toBase64(JSON.stringify(value));

function setup(me = '@me') {
  const fake = fakeChat();
  const { caps } = fake.chat.client as unknown as { caps: Set<string> };
  for (const cap of ['draft/bot-cmds', 'obby.world/channel-bots', 'labeled-response']) caps.add(cap);
  fake.feed(':me!u@h JOIN #c', `:s 353 me = #c :${me} helper other`, ':s 366 me #c :End');
  fake.sent.length = 0;
  return { ...fake, channel: fake.chat.find('#c')! };
}

/** The server answers `CHANNEL #c BOT LIST` with `bots`. */
function offering(fake: ReturnType<typeof setup>, ...bots: string[]) {
  const answer = [...bots.map((b) => `NOTE CHANNEL BOT #c ${b}`), 'NOTE CHANNEL BOT_END #c :End'];
  return vi.spyOn(fake.chat.client, 'request').mockImplementation(async () => answer.map((line) => parse(`:s ${line}`)!));
}

describe('the bots of a channel', () => {
  it('are known from the lists of the server', () => {
    const { chat, channel, feed, sent } = setup();
    const tell = (event: string, commands: unknown[]) =>
      feed(
        ':s BATCH +b obby.world/bot-list',
        `@batch=b;draft/bot-cmds=x;obby.world/bot-info=${info({ event, nick: 'helper', commands })} :helper!b@h TAGMSG *`,
        '@batch=b;draft/bot-cmds :other!o@h TAGMSG *',
        ':s BATCH -b',
      );
    tell('add', [WEATHER]);
    const names = () => chat.bots.offers(chat.placeOf(channel), () => false).map((o) => o.written);
    expect(names()).toEqual(['weather']);
    expect(chat.bots.known.peek().get('helper')?.marked).toBe(true);
    tell('update', [{ ...WEATHER, name: 'rain' }]);
    expect(names()).toEqual(['rain']);
    // Who anybody can write to stays known without a common channel.
    feed(':me!u@h JOIN #d', ':me!u@h PART #d', ':helper!b@h PART #c');
    expect(chat.bots.known.peek().has('helper')).toBe(true);
    tell('remove', []);
    expect(names()).toEqual([]);
    expect(sent.filter((l) => l.includes('TAGMSG'))).toEqual([]);
  });

  it('are asked when the list does not say their commands', () => {
    const { chat, channel, feed, sent } = setup();
    const asked = () => sent.filter((l) => l.includes('draft/bot-cmds-query')).map((l) => l.trim().split(' ').at(-1));
    const tell = (nick: string) => feed(`@draft/bot-cmds=x :${nick}!b@h TAGMSG *`);
    tell('helper');
    expect(asked()).toEqual([]);
    chat.bots.want(chat.placeOf(channel));
    tell('helper');
    tell('helper');
    expect(asked()).toEqual(['#c', 'helper']);
  });

  it('are not asked for what the list says, also when somebody wants to know', () => {
    const { chat, channel, feed, sent } = setup();
    chat.bots.want(chat.placeOf(channel));
    sent.length = 0;
    feed(`@draft/bot-cmds=x;obby.world/bot-info=${info({ event: 'add', nick: 'helper', commands: [WEATHER] })} :helper!b@h TAGMSG *`);
    expect(sent.filter((l) => l.includes('bot-cmds-query'))).toEqual([]);
    expect(chat.bots.offers(chat.placeOf(channel), () => false).map((o) => o.written)).toEqual(['weather']);
  });

  it('answer to a message like a reply', () => {
    const { feed, channel } = setup();
    feed('@msgid=q :other!o@h PRIVMSG #c :weather?', '@msgid=a;+obby.world/invoked-by=q :helper!b@h PRIVMSG #c :22C');
    expect(channel.lines.peek().at(-1)?.replyTo).toBe('q');
  });

  it('are listed with those that wait for a decision first', async () => {
    const fake = setup();
    offering(fake, 'dice PRESENT :Rolls dice', 'helper OFFERED :Help bot', 'rss REQUESTED bob :for the news', 'zed EATEN :x');
    expect(await channelBots(fake.chat, fake.channel)).toEqual([
      { nick: 'rss', state: 'requested', by: 'bob', text: 'for the news' },
      { nick: 'dice', state: 'present', by: '', text: 'Rolls dice' },
      { nick: 'helper', state: 'offered', by: '', text: 'Help bot' },
    ]);
  });

  it('can be managed by operators, and asked for by the others', async () => {
    const labels = async (me: string) => {
      const fake = setup(me);
      offering(fake, 'dice PRESENT :Rolls dice', 'helper OFFERED :Help bot', 'rss REQUESTED :News');
      const scope = new Scope();
      const section = botSection(fake.chat, fake.channel, scope);
      await vi.waitFor(() => expect(section.querySelectorAll('li')).toHaveLength(3));
      const buttons = [...section.querySelectorAll('button')];
      return { fake, scope, section, buttons, names: buttons.map((b) => b.getAttribute('aria-label')) };
    };
    const operator = await labels('@me');
    expect(operator.names).toEqual(['Add: rss', 'Refuse: rss', 'Remove: dice', 'Add: helper']);
    operator.buttons[2]!.click();
    expect(operator.fake.sent.at(-1)?.trim()).toBe('CHANNEL #c BOT DEL dice');
    // The server says that it is done.
    offering(operator.fake, 'helper OFFERED :Help bot');
    operator.fake.feed(':s NOTE CHANNEL BOT_REMOVED #c dice :The bot left');
    await vi.waitFor(() => expect(operator.section.querySelectorAll('li')).toHaveLength(1));
    operator.scope.dispose();

    const member = await labels('me');
    expect(member.names).toEqual(['Ask for it: helper']);
    member.section.querySelector('input')!.value = 'for the picnic';
    member.buttons[0]!.click();
    expect(member.fake.sent.at(-1)?.trim()).toBe('CHANNEL #c BOT ASK helper :for the picnic');
    member.scope.dispose();
  });

  it('are asked for in plain words, with the text of a stranger as text', () => {
    const { feed, channel } = setup();
    feed(':s NOTE CHANNEL BOT_REQUESTED #c helper bob :for the\u202epicnic');
    expect(channel.lines.peek().at(-1)?.text).toBe('bob would like the bot helper here: “for the picnic”. Decide with /bots.');
    expect(readBotNews(['CHANNEL', 'BOT_REQUESTED', '#c', 'helper', '*', ''])?.text).toBe('somebody would like the bot helper here. Decide with /bots.');
    expect(readBotNews(['CHANNEL', 'ACCESS', '#c', 'x'])).toBeNull();
  });

  it('open with /bots, in channels only', () => {
    const { chat, channel } = setup();
    const bots = vi.fn();
    command(chat, channel, 'bots', { bots });
    command(chat, chat.server, 'bots', { bots });
    expect(bots).toHaveBeenCalledTimes(1);
  });
});
