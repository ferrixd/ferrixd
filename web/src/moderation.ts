/**
 * What a channel operator does to people and to the channel: kick, ban,
 * mute, operator and voice status, and the lists behind them.
 */

import { t } from './i18n';
import type { Buffer, Chat } from './state';

/** Prefix of a mute (`EXTBAN`): who matches may join, but not speak. */
const MUTE = '~m:';
/** Prefix of an entry that ends by itself (`EXTBAN`): `~t:<minutes>:<mask>` to
 * set it, with the time of the end in the list. */
const TIMED = '~t:';
const ENDS = /^~t:(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ):/;

/** The lengths to choose from, in minutes. */
export const LENGTHS = [10, 60, 24 * 60, 7 * 24 * 60, 30 * 24 * 60] as const;

/** How to ban or mute somebody. */
export interface BanOptions {
  /** Let them join, but not speak. */
  mute?: boolean | undefined;
  /** When it ends by itself, in minutes; without it, it does not. */
  minutes?: number | undefined;
}

/** An entry of the ban list. */
export interface Ban {
  /** The mask as the server lists it. */
  mask: string;
  /** Whom it is about, without the prefix of a mute and the end. */
  who: string;
  mute: boolean;
  by: string;
  /** When it was set (ms), 0 if unknown. */
  at: number;
  /** When it ends by itself (ms), 0 if it does not. */
  until: number;
}

/** Whether the server can end bans and mutes by itself. */
export const canEnd = (chat: Chat): boolean => chat.client.isupport.get('EXTBAN')?.split(',')[1]?.includes('t') ?? false;

/** The minutes in `90`, `30m`, `2h`, `1d` or `1w`; undefined for other words. */
export function minutesOf(word: string): number | undefined {
  const [, count, unit = 'm'] = /^(\d{1,7})([mhdw])?$/.exec(word) ?? [];
  const minutes = Number(count) * { m: 1, h: 60, d: 24 * 60, w: 7 * 24 * 60 }[unit as 'm' | 'h' | 'd' | 'w'];
  return minutes > 0 ? minutes : undefined;
}

const isMask = (text: string): boolean => /[!@*?~]/.test(text);
/** A host, an address or a range: no nick has these characters. */
const isHost = (text: string): boolean => /[.:/]/.test(text);

/** A mask as the server lists it (`normalize_ban_mask`). */
function fullMask(mask: string): string {
  if (mask.startsWith('~')) return mask;
  if (mask.includes('!')) return mask.includes('@') ? mask : `${mask}@*`;
  if (mask.includes('@')) return `*!${mask}`;
  return isHost(mask) ? `*!*@${mask}` : `${mask}!*@*`;
}

/** The masks that stand for `nick`, the most reliable first: the account
 * (it stays theirs with another nick and address), the host, the nick. */
async function masksOf(chat: Chat, nick: string): Promise<string[]> {
  if (isMask(nick) || isHost(nick)) return [fullMask(nick)];
  const { client } = chat;
  const account = chat.accountOf(nick);
  const masks = account && client.isupport.get('EXTBAN')?.includes('a') ? [`~a:${account}`] : [];
  const answer = client.has('labeled-response') ? await client.request('USERHOST', [nick], {}, { quiet: true }) : [];
  const host = /=[-+][^@\s]+@(\S+)/.exec(answer.find((m) => m.command === '302')?.params.at(-1) ?? '')?.[1];
  if (host) masks.push(`*!*@${host}`);
  return [...masks, `${nick}!*@*`];
}

export function kick(chat: Chat, buffer: Buffer, nick: string, reason = ''): void {
  chat.client.send('KICK', [buffer.name.peek(), nick, ...(reason ? [reason] : [])]);
}

/** Ban (or only `mute`) somebody, by nick or by mask. */
export async function ban(chat: Chat, buffer: Buffer, who: string, { mute, minutes }: BanOptions = {}): Promise<void> {
  if (minutes && !canEnd(chat)) {
    // (Better none than one that nobody expects to stay.)
    chat.toast(t('moderation.cannotEnd'), 'error');
    return;
  }
  const [mask] = await masksOf(chat, who);
  chat.client.send('MODE', [buffer.name.peek(), '+b', `${minutes ? `${TIMED}${minutes}:` : ''}${mute ? MUTE : ''}${mask}`]);
}

/** Take back what keeps `who` out (or, with `mute`, silent). */
export async function unban(chat: Chat, buffer: Buffer, who: string, mute = false): Promise<void> {
  const [masks, list] = await Promise.all([masksOf(chat, who), bans(chat, buffer)]);
  const wanted = new Set(masks.map((m) => m.toLowerCase()));
  const found = list.filter((b) => b.mute === mute && wanted.has(b.who.toLowerCase()));
  if (!found.length) {
    chat.toast(t(mute ? 'moderation.notMuted' : 'moderation.notBanned', { who, channel: buffer.name.peek() }), 'error');
    return;
  }
  lift(chat, buffer, found);
}

/** Remove entries of the ban list. */
export function lift(chat: Chat, buffer: Buffer, entries: readonly Ban[]): void {
  change(chat, buffer, '-', 'b', entries.map((b) => b.mask));
}

/** Give (or take) operator (`o`) or voice (`v`) status. */
export function setStatus(chat: Chat, buffer: Buffer, nicks: readonly string[], mode: 'o' | 'v', on: boolean): void {
  change(chat, buffer, on ? '+' : '-', mode, nicks);
}

/** One mode with many parameters, as few at a time as the server takes. */
function change(chat: Chat, buffer: Buffer, sign: '+' | '-', mode: string, values: readonly string[]): void {
  const most = Number(chat.client.isupport.get('MODES')) || 3;
  for (let i = 0; i < values.length; i += most) {
    const some = values.slice(i, i + most);
    chat.client.send('MODE', [buffer.name.peek(), sign + mode.repeat(some.length), ...some]);
  }
}

/** Ask for the modes of a channel, so `buffer.modes` holds them. Says whether
 * the server told them. */
export async function loadModes(chat: Chat, buffer: Buffer, quiet: true | 'errors' = true): Promise<boolean | 'outside'> {
  if (!chat.client.has('labeled-response')) return false;
  const answer = await chat.client.request('MODE', [buffer.name.peek()], {}, { quiet });
  const [, , letters = '', ...args] = answer.find((m) => m.command === '324')?.params ?? [];
  // (Who is not in a hidden channel is told nothing else. It may look as if
  // one were in it, after a new connection that was not let in again.)
  if (!letters) return answer.some((m) => m.command === '403' || m.command === '442') && 'outside';
  const valued = (chat.client.isupport.get('CHANMODES') ?? 'beI,k,l,').split(',').slice(1, 3).join('');
  buffer.modes.value = new Map([...letters.replace('+', '')].map((c) => [c, valued.includes(c) ? (args.shift() ?? '') : ''] as const));
  // Modes that have a name only.
  const named = [...chat.client.modeNames].filter(([, m]) => m.type === 4 && !m.letter).map(([name]) => name);
  if (!named.length) return true;
  const props = await chat.client.request('PROP', [buffer.name.peek()], {}, { quiet: true });
  const on = props.filter((m) => m.command === '961').flatMap((m) => m.params.slice(2)).flatMap((p) => p.split(' '));
  buffer.modes.value = new Map([...buffer.modes.peek(), ...named.filter((name) => on.includes(name)).map((name) => [name, ''] as const)]);
  return true;
}

/** The bans and mutes of a channel, newest first. */
export async function bans(chat: Chat, buffer: Buffer): Promise<Ban[]> {
  if (!chat.client.has('labeled-response')) return [];
  const answer = await chat.client.request('MODE', [buffer.name.peek(), 'b'], {}, { quiet: true });
  const list = answer
    .filter((m) => m.command === '367')
    .map(({ params: [, , mask = '', by = '', at = ''] }) => {
      const [prefix = '', end = ''] = ENDS.exec(mask) ?? [];
      const whom = mask.slice(prefix.length);
      const mute = whom.startsWith(MUTE);
      return { mask, mute, who: mute ? whom.slice(MUTE.length) : whom, until: Date.parse(end) || 0, by: by.split('!')[0] ?? '', at: Number(at) * 1000 || 0 };
    });
  return list.sort((a, b) => b.at - a.at);
}
