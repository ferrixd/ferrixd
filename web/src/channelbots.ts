/**
 * The bots a channel can have (`CHANNEL <#channel> BOT`): which the server
 * offers, asking for one, and the decision of the channel's operators.
 */

import { plain } from './botcmds';
import { t } from './i18n';
import type { Buffer, Chat } from './state';

/** `requested`: somebody asked; `denied`: refused, for a day. */
export type BotState = 'present' | 'offered' | 'requested' | 'denied';
const STATES = new Set<string>(['present', 'offered', 'requested', 'denied']);

export interface ChannelBot {
  nick: string;
  state: BotState;
  /** Who asked, if the server says so (to operators). */
  by: string;
  /** What the bot is, or why somebody would like it. */
  text: string;
}

/** Something the server tells about the bots of a channel. */
export interface BotNews {
  channel: string;
  text: string;
}

/** The bots for a channel, those that wait for a decision first. */
export async function channelBots(chat: Chat, buffer: Buffer): Promise<ChannelBot[]> {
  if (!chat.client.has('obby.world/channel-bots') || !chat.client.has('labeled-response')) return [];
  const answer = await chat.client.request('CHANNEL', [buffer.name.peek(), 'BOT', 'LIST'], {}, { quiet: true });
  const bots: ChannelBot[] = [];
  for (const { command, params } of answer) {
    if (command !== 'NOTE' || params[0] !== 'CHANNEL' || params[1] !== 'BOT') continue;
    const [, , , nick = '', word = '', ...rest] = params;
    const state = word.toLowerCase();
    if (nick && STATES.has(state)) bots.push({ nick, state: state as BotState, by: rest.length > 1 ? rest[0]! : '', text: plain(rest.at(-1)) });
  }
  return bots.sort((a, b) => Number(b.state === 'requested') - Number(a.state === 'requested') || a.nick.localeCompare(b.nick));
}

export type BotVerb = 'ADD' | 'DEL' | 'ASK' | 'DENY';

export function changeBot(chat: Chat, buffer: Buffer, verb: BotVerb, nick: string, text = ''): void {
  chat.client.send('CHANNEL', [buffer.name.peek(), 'BOT', verb, nick, ...(text ? [text] : [])]);
}

/** The words for a `NOTE CHANNEL BOT_…`. */
export function readBotNews(params: readonly string[]): BotNews | null {
  const [command, code = '', channel = '', nick = '', by = ''] = params;
  if (command !== 'CHANNEL' || !code.startsWith('BOT_')) return null;
  const said = plain(params.at(-1));
  switch (code) {
    case 'BOT_REQUESTED': {
      const who = by === '*' ? t('channelBots.somebody') : by;
      return { channel, text: t(said ? 'channelBots.requestedWhy' : 'channelBots.requested', { by: who, nick, text: said }) };
    }
    case 'BOT_ASKED':
      return { channel, text: t('channelBots.asked', { nick }) };
    case 'BOT_ADDED':
      return { channel, text: t('channelBots.added', { nick }) };
    case 'BOT_REMOVED':
      return { channel, text: t('channelBots.removed', { nick }) };
    default:
      return { channel, text: `${nick}: ${said}` };
  }
}
