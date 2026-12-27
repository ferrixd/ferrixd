/**
 * Commands of bots (`draft/bot-cmds`): which there are, and calling them.
 *
 * What a bot sends about itself is text from a stranger. It is checked and
 * cut to size here, only ever shown as text, and says where it comes from.
 */

import { type Signal, signal } from '@bquery/bquery/reactive';

import { t } from './i18n';
import type { IrcClient } from './irc/client';
import type { Message } from './irc/message';
import { fromBase64, toBase64 } from './irc/sasl';

export const BOT_CMDS = 'draft/bot-cmds';
const QUERY = '+draft/bot-cmds-query';
const LIST = '+draft/bot-cmds';
const CHANGED = '+draft/bot-cmds-changed';
const CALL = '+draft/bot-cmd';
export const CALL_ERROR = '+draft/bot-cmd-error';
/** What the server says about a bot (`obby.world/channel-bots`): all about it,
 * or only its commands' names. Nobody else can send a tag without `+`. */
const INFO = 'obby.world/bot-info';
const NAMES = 'draft/bot-cmds';

/** Most of anything kept of one bot, and of bots. */
const MAX_COMMANDS = 64;
const MAX_OPTIONS = 16;
const MAX_CHOICES = 64;
const MAX_BOTS = 200;
const MAX_LIST = 64 * 1024;
const MAX_TEXT = 200;
/** Calls remembered to know their answers. */
const MAX_CALLS = 200;
/** What is known this long is asked for again. */
const FRESH_MS = 24 * 60 * 60 * 1000;

/** Names people type secrets after. A bot's command of such a name is only
 * reached by naming the bot, too. */
const DELICATE = new Set(['oper', 'pass', 'password', 'login', 'logon', 'identify', 'auth', 'register', 'nickserv', 'ns', 'chanserv', 'cs', 'ghost', 'recover', 'sasl', 'quit', 'connect', 'server']);

export type Context = 'public' | 'private' | 'pm';
export type OptionType = 'string' | 'int' | 'bool' | 'user' | 'channel';
export type Value = string | number | boolean;

export interface BotOption {
  name: string;
  type: OptionType;
  required: boolean;
  description: string;
  choices: Value[];
}

export interface BotCommand {
  name: string;
  description: string;
  contexts: Context[];
  options: BotOption[];
}

export interface Bot {
  nick: string;
  /** Has the bot mode `+B`: at least it does not pretend to be a person. */
  marked: boolean;
  commands: BotCommand[];
}

/** A command in a place, with who has it. */
export interface Offer {
  bot: Bot;
  command: BotCommand;
  /** How it is written: with the bot's name where the plain name is not
   * clear, or not safe. */
  written: string;
}

const NAME = /^[\p{L}\p{N}_-]{1,32}$/u;
const CONTEXTS = new Set<unknown>(['public', 'private', 'pm']);
const TYPES = new Set<unknown>(['string', 'int', 'bool', 'user', 'channel']);
export const record = (v: unknown): Record<string, unknown> | null => (v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : null);
export const list = (v: unknown, max: number): unknown[] => (Array.isArray(v) ? v.slice(0, max) : []);
/** One line of plain text (no control characters, nor those that turn the
 * reading direction). */
export const plain = (v: unknown): string =>
  typeof v === 'string'
    ? // eslint-disable-next-line no-control-regex
      v.replace(/[\u0000-\u001f\u007f-\u009f\u200e\u200f\u2028-\u202e\u2066-\u2069]+/g, ' ').trim().slice(0, MAX_TEXT)
    : '';

/** The JSON object in the value of a tag. */
export function decode(value: string | undefined): Record<string, unknown> | null {
  if (!value || value.length > MAX_LIST) return null;
  try {
    return record(JSON.parse(new TextDecoder().decode(fromBase64(value))));
  } catch {
    return null;
  }
}

/** Whether a bot can take `value` for an option of this type (as ferrixd's own
 * bots check it). */
function fits(type: OptionType, value: unknown): boolean {
  if (type === 'int') return Number.isSafeInteger(value);
  if (type === 'bool') return typeof value === 'boolean';
  if (typeof value !== 'string') return false;
  if (type === 'string') return true;
  // One word that can stand in an IRC line.
  return /^[^\s,:][^\s,]{0,63}$/.test(value) && /^[#&]/.test(value) === (type === 'channel');
}

function readOption(raw: unknown): BotOption | null {
  const o = record(raw);
  if (!o || typeof o.name !== 'string' || !NAME.test(o.name) || !TYPES.has(o.type)) return null;
  const type = o.type as OptionType;
  const choices = list(o.choices, MAX_CHOICES).filter((c): c is Value => fits(type, c));
  // Without the ones that do not fit, others would be allowed that are not.
  if (choices.length !== list(o.choices, MAX_CHOICES).length) return null;
  return { name: o.name, type, required: o.required === true, description: plain(o.description), choices };
}

/** The commands in the value of a `+draft/bot-cmds` tag. A command that is
 * not described properly is left out: it could not be called properly. */
export function readCommands(value: string | undefined): BotCommand[] | null {
  return commandsIn(decode(value));
}

function commandsIn(raw: Record<string, unknown> | null): BotCommand[] | null {
  if (!raw || !Array.isArray(raw.commands)) return null;
  const commands = new Map<string, BotCommand>();
  for (const item of list(raw.commands, MAX_COMMANDS)) {
    const c = record(item);
    if (!c || typeof c.name !== 'string' || !NAME.test(c.name)) continue;
    const given = list(c.options, MAX_OPTIONS);
    const options = given.map(readOption).filter((o) => o !== null);
    const contexts = list(c.contexts, 3).filter((x): x is Context => CONTEXTS.has(x));
    if (options.length !== given.length || !contexts.length) continue;
    const name = c.name.toLowerCase();
    if (!commands.has(name)) commands.set(name, { name, description: plain(c.description), contexts, options });
  }
  return [...commands.values()];
}

/** `city:Berlin days:2`, or the values alone in their order. A text with
 * spaces stands in quotes; the last value may go without them. */
export function readOptions(command: BotCommand, text: string): Record<string, Value> {
  const words: { name: string | null; value: string }[] = [];
  for (const [, name, quoted, bare] of text.matchAll(/(?:([\p{L}\p{N}_-]+):(?=\S))?(?:"([^"]*)"|(\S+))/gu)) {
    const known = name && command.options.some((o) => o.name === name);
    words.push(known ? { name, value: quoted ?? bare ?? '' } : { name: null, value: (name ? `${name}:` : '') + (quoted ?? bare ?? '') });
  }
  const given = new Map<string, string>();
  for (const { name, value } of words) if (name) given.set(name, value);
  const open = command.options.filter((o) => !given.has(o.name));
  const loose = words.filter((w) => !w.name).map((w) => w.value);
  loose.forEach((value, i) => {
    const option = open[Math.min(i, open.length - 1)];
    if (!option || (i >= open.length && option.type !== 'string')) throw new Error(t('bots.tooMany', { value }));
    const before = given.get(option.name);
    given.set(option.name, before === undefined ? value : `${before} ${value}`);
  });
  const options: Record<string, Value> = {};
  for (const option of command.options) {
    const value = given.get(option.name);
    if (value === undefined) {
      if (option.required) throw new Error(t('bots.missing', { option: option.name, usage: usage(command) }));
      continue;
    }
    options[option.name] = readValue(option, value);
  }
  return options;
}

function readValue(option: BotOption, text: string): Value {
  const { name, choices } = option;
  if (choices.length) {
    const choice = choices.find((c) => String(c).toLowerCase() === text.toLowerCase());
    if (choice === undefined) throw new Error(t('bots.notAChoice', { option: name, choices: choices.join(', ') }));
    return choice;
  }
  switch (option.type) {
    case 'int':
      if (/^[+-]?\d{1,15}$/.test(text)) return Number(text);
      throw new Error(t('bots.notANumber', { option: name }));
    case 'bool':
      if (/^(true|yes|on|1|ja|an)$/i.test(text)) return true;
      if (/^(false|no|off|0|nein|aus)$/i.test(text)) return false;
      throw new Error(t('bots.notABool', { option: name }));
    case 'user':
      return text.replace(/^@/, '');
    case 'channel':
      if (/^[#&]/.test(text)) return text;
      throw new Error(t('bots.notAChannel', { option: name }));
    default:
      return text;
  }
}

/** `city [days]` */
export function usage(command: BotCommand): string {
  return command.options.map((o) => (o.required ? o.name : `[${o.name}]`)).join(' ');
}

/** A call as its caller would type it. */
export function writeCall(name: string, options: Record<string, unknown>): string {
  const words = Object.entries(options)
    .filter(([, v]) => ['string', 'number', 'boolean'].includes(typeof v))
    .map(([k, v]) => `${plain(k)}:${/\s|^$/.test(String(v)) ? `"${plain(String(v))}"` : plain(String(v))}`);
  return [`/${plain(name)}`, ...words].join(' ');
}

export interface Call {
  text: string;
  /** The channel it is about, if it went to the bot alone. */
  channel?: string;
}

/** The call in a `TAGMSG`. */
export function readCall(msg: Message): Call | null {
  const raw = decode(msg.tags[CALL]);
  if (!raw || typeof raw.name !== 'string' || !raw.name) return null;
  const call: Call = { text: writeCall(raw.name, record(raw.options) ?? {}) };
  if (typeof raw.channel === 'string') call.channel = raw.channel;
  return call;
}

/** Where commands are typed: a channel with who is in it, or a direct
 * conversation. */
export interface Place {
  name: string;
  channel: boolean;
  has: (nick: string) => boolean;
}

const BOT_LISTS = 'obby.world/channel-bots';

export class Bots {
  /** By folded nick. */
  readonly known: Signal<ReadonlyMap<string, Bot>> = signal(new Map());
  /** When a bot or a channel was asked. */
  private readonly asked = new Map<string, number>();
  /** Our calls, by message ID, with the conversation they were made in. */
  private readonly calls = new Map<string, string>();

  /** `readable` says why nothing may go out readable to a conversation: it is
   * encrypted, and bots cannot read that. */
  constructor(
    private readonly client: IrcClient,
    private readonly readable: (target: string) => string | null = () => null,
  ) {}

  /** (Without `echo-message` a call would not be seen, nor its answer find
   * its place.) */
  private get on(): boolean {
    return ['message-tags', 'batch', 'echo-message', BOT_CMDS].every((cap) => this.client.has(cap));
  }

  /** Somebody starts to type a command in `place`: ask what there is. */
  want(place: Place): void {
    this.ask(place.name);
  }

  private ask(target: string): void {
    const key = this.client.fold(target);
    const last = this.asked.get(key);
    if (!this.on || (last !== undefined && Date.now() - last < FRESH_MS) || this.readable(target)) return;
    // (What does not get into the queue is tried again the next time.)
    if (this.client.send('TAGMSG', [target], { [QUERY]: '' })) this.asked.set(key, Date.now());
  }

  /** A connection is gone, and with it who was there. */
  reset(): void {
    this.asked.clear();
    if (this.known.peek().size) this.known.value = new Map();
  }

  /** Forget the bot `nick` (it left, or is somebody else now). */
  forget(nick: string): void {
    const key = this.client.fold(nick);
    this.asked.delete(key);
    if (!this.known.peek().has(key)) return;
    const known = new Map(this.known.peek());
    known.delete(key);
    this.known.value = known;
  }

  /** `from` is `to` now, with the same commands. */
  renamed(from: string, to: string): void {
    const bot = this.known.peek().get(this.client.fold(from));
    this.forget(from);
    this.forget(to);
    if (bot) this.known.value = new Map([...this.known.peek(), [this.client.fold(to), { ...bot, nick: to }]]);
  }

  /** Forget the bots whose (folded) nick is not `here`. */
  keep(here: (nick: string) => boolean): void {
    // (The server says who is out of sight, and who is to be known all the same.)
    if (this.client.has(BOT_LISTS)) return;
    for (const nick of [...this.known.peek().keys()]) if (!here(nick)) this.forget(nick);
  }

  /** A bot came to `channel`: ask it, if the channel was asked before. */
  arrived(msg: Message, channel: string): void {
    if ('bot' in msg.tags && msg.source && this.asked.has(this.client.fold(channel))) this.ask(msg.source.name);
  }

  /** A `TAGMSG` about commands, but not a call. Says whether it was one. */
  heard(msg: Message): boolean {
    const nick = msg.source?.name;
    if (INFO in msg.tags || NAMES in msg.tags) {
      const info = decode(msg.tags[INFO]);
      if (nick && info?.event === 'remove') this.forget(nick);
      else if (nick) {
        const commands = commandsIn(info);
        if (commands) this.learn(nick, true, commands);
        // The server leaves out what is too long, and what it does not know:
        // the bot says it, if somebody wanted to know.
        else if (this.known.peek().has(this.client.fold(nick)) || this.asked.size) this.ask(nick);
      }
      return true;
    }
    if (LIST in msg.tags) {
      if (nick) this.learn(nick, 'bot' in msg.tags, readCommands(msg.tags[LIST]));
      return true;
    }
    if (CHANGED in msg.tags) {
      if (nick) {
        const used = this.known.peek().has(this.client.fold(nick)) || this.asked.has(this.client.fold(msg.params[0] ?? ''));
        this.forget(nick);
        if (used) this.ask(nick);
      }
      return true;
    }
    return QUERY in msg.tags;
  }

  /** A list that came in several messages. */
  heardBatch(messages: readonly Message[]): void {
    const [first] = messages;
    if (first?.source) this.learn(first.source.name, 'bot' in first.tags, readCommands(messages.map((m) => m.tags[LIST] ?? '').join('')));
  }

  private learn(nick: string, marked: boolean, commands: BotCommand[] | null): void {
    const key = this.client.fold(nick);
    if (!commands || key === this.client.fold(this.client.nick.peek())) return;
    const known = new Map(this.known.peek());
    known.delete(key);
    if (commands.length) known.set(key, { nick, marked, commands });
    if (known.size > MAX_BOTS) known.delete(known.keys().next().value!);
    this.known.value = known;
  }

  /** The commands that can be used in `place`; `taken` are the client's own. */
  offers(place: Place, taken: (name: string) => boolean): Offer[] {
    const here: { bot: Bot; command: BotCommand }[] = [];
    for (const bot of this.known.value.values()) {
      if (!place.has(bot.nick)) continue;
      for (const command of bot.commands) if (context(command, place)) here.push({ bot, command });
    }
    const count = new Map<string, number>();
    for (const { command } of here) count.set(command.name, (count.get(command.name) ?? 0) + 1);
    return here
      .map(({ bot, command }) => {
        const clear = count.get(command.name) === 1 && !taken(command.name) && !DELICATE.has(command.name);
        return { bot, command, written: clear ? command.name : `${command.name}@${bot.nick}` };
      })
      .sort((a, b) => a.written.localeCompare(b.written));
  }

  /** Call the command typed as `verb` with `text` behind it. False when no
   * bot here has it; throws when the values do not fit. */
  call(place: Place, verb: string, text: string, taken: (name: string) => boolean): boolean {
    const offers = this.offers(place, taken);
    const wanted = this.client.fold(verb);
    const offer = offers.find((o) => this.client.fold(o.written) === wanted) ?? offers.find((o) => this.client.fold(`${o.command.name}@${o.bot.nick}`) === wanted);
    if (!offer) {
      const several = offers.filter((o) => o.command.name === verb.toLowerCase());
      if (several.length) throw new Error(t('bots.sayWhich', { commands: several.map((o) => `/${o.written}`).join(', ') }));
      return false;
    }
    const refused = this.readable(place.name);
    if (refused) throw new Error(refused);
    const { bot, command } = offer;
    const where = context(command, place);
    const call: Record<string, unknown> = { name: command.name, options: readOptions(command, text) };
    if (where === 'public') call.bot = bot.nick;
    if (where === 'private') call.channel = place.name;
    const value = toBase64(JSON.stringify(call));
    // (What fits in the tags of a message.)
    if (value.length > 4000) throw new Error(t('bots.tooLong'));
    if (!this.client.send('TAGMSG', [where === 'public' ? place.name : bot.nick], { [CALL]: value })) throw new Error(t('chat.notSent'));
    return true;
  }

  /** Our call `msgid` came back from the server. */
  called(msgid: string | undefined, place: string): void {
    if (!msgid) return;
    this.calls.set(msgid, place);
    if (this.calls.size > MAX_CALLS) this.calls.delete(this.calls.keys().next().value!);
  }

  /** The conversation our call `msgid` was made in. */
  placeOf(msgid: string | undefined): string | undefined {
    return msgid === undefined ? undefined : this.calls.get(msgid);
  }
}

/** How `command` is called in `place`: for all to see if it can be. */
function context(command: BotCommand, place: Place): Context | null {
  if (!place.channel) return command.contexts.includes('pm') ? 'pm' : null;
  return (['public', 'private'] as const).find((c) => command.contexts.includes(c)) ?? null;
}

/** Why a bot refused a call, in plain words. */
export function callError(code: string, text: string): string {
  const known = ['INVALID_COMMAND', 'INVALID_OPTIONS', 'BAD_CONTEXT', 'NOT_PERMITTED'].includes(code);
  return known ? t(`bots.error.${code}`, { text }) : text;
}
