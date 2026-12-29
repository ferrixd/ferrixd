/**
 * Completion in the composer: nicks (`@al`, or Tab after `al`), channels
 * (`#ru`), emoji (`:smi`) and slash commands. {@link completionsAt} finds
 * them, {@link attachCompletion} shows them above the text field.
 */

import { type Offer, usage } from '../botcmds';
import { i18n, t } from '../i18n';
import type { Buffer, Chat } from '../state';
import { type Scope, h } from './dom';
import { searchEmoji } from './emoji-data';

export interface Completion {
  /** What goes into the text. */
  value: string;
  label: string;
  hint?: string;
}

export interface Completions {
  /** The part of the text a completion replaces. */
  start: number;
  end: number;
  items: Completion[];
}

/** The slash commands, with what they take, and the IRC command they send:
 * one the server does not offer is not suggested. */
export const COMMANDS: { name: string; args: string; irc?: string }[] = [
  { name: 'join', args: '#channel [key]', irc: 'JOIN' },
  { name: 'part', args: '[reason]', irc: 'PART' },
  { name: 'msg', args: 'nick text', irc: 'PRIVMSG' },
  { name: 'me', args: 'text', irc: 'PRIVMSG' },
  { name: 'topic', args: '[text]', irc: 'TOPIC' },
  { name: 'nick', args: 'nick', irc: 'NICK' },
  { name: 'list', args: '[text]', irc: 'LIST' },
  { name: 'bots', args: '' },
  { name: 'invite', args: 'nick [#channel]', irc: 'INVITE' },
  { name: 'ignore', args: 'nick' },
  { name: 'unignore', args: 'nick' },
  { name: 'kick', args: 'nick [reason]', irc: 'KICK' },
  { name: 'ban', args: 'nick [30m|2h|1d]', irc: 'MODE' },
  { name: 'unban', args: 'nick', irc: 'MODE' },
  { name: 'mute', args: 'nick [30m|2h|1d]', irc: 'MODE' },
  { name: 'unmute', args: 'nick', irc: 'MODE' },
  { name: 'op', args: 'nick', irc: 'MODE' },
  { name: 'deop', args: 'nick', irc: 'MODE' },
  { name: 'voice', args: 'nick', irc: 'MODE' },
  { name: 'devoice', args: 'nick', irc: 'MODE' },
  { name: 'mode', args: '[modes]', irc: 'MODE' },
  { name: 'away', args: '[text]', irc: 'AWAY' },
  { name: 'back', args: '', irc: 'AWAY' },
  { name: 'search', args: '[text]', irc: 'SEARCH' },
  { name: 'quote', args: 'line' },
  { name: 'help', args: '' },
];

const MAX = 8;

/** Words the client takes itself, besides those it lists. */
const OTHER_NAMES = new Set(['j', 'leave', 'query', 'raw']);
export const isOwnCommand = (name: string): boolean => OTHER_NAMES.has(name) || COMMANDS.some((c) => c.name === name);

const offersIn = (chat: Chat, buffer: Buffer): Offer[] => (buffer.kind === 'server' || chat.encryption.encrypts(buffer) ? [] : chat.bots.offers(chat.placeOf(buffer), isOwnCommand));

/** Whose command it is, and what that is worth. */
const from = ({ bot }: Offer): string => t(bot.marked ? 'bots.from' : 'bots.fromUnmarked', { nick: bot.nick });

/** What fits at the caret behind a bot's command: its options, and the
 * choices of the one being typed. */
function optionsAt(chat: Chat, buffer: Buffer, before: string, word: string, tab: boolean): Completion[] {
  const verb = /^\/(\S+)\s/.exec(before)?.[1]?.toLowerCase();
  const offer = verb && offersIn(chat, buffer).find((o) => [o.written, `${o.command.name}@${o.bot.nick}`].some((w) => w.toLowerCase() === verb));
  if (!offer) return [];
  const { options } = offer.command;
  const [, name, typed = ''] = /^([^:]+):(.*)$/.exec(word) ?? [];
  const option = options.find((o) => o.name === name);
  if (option) {
    const choices = option.choices.length ? option.choices.map(String) : option.type === 'bool' ? ['true', 'false'] : [];
    return choices
      .filter((c) => c.toLowerCase().startsWith(typed.toLowerCase()))
      .map((c) => ({ value: `${option.name}:${/\s/.test(c) ? `"${c}"` : c} `, label: c, hint: option.name }));
  }
  const open = options.filter((o) => !before.includes(` ${o.name}:`));
  // Complete as it is: Enter sends it, Tab shows what else there is.
  if (!word && !tab && !open.some((o) => o.required)) return [];
  return open
    .filter((o) => o.name.startsWith(word))
    .map((o) => ({ value: `${o.name}:`, label: o.required ? o.name : `[${o.name}]`, hint: [o.description, o.choices.join(', ')].filter(Boolean).join(' · ').slice(0, 120) }));
}

export function completionsAt(chat: Chat, buffer: Buffer, text: string, caret: number, tab = false): Completions | null {
  const before = text.slice(0, caret);
  const word = /\S*$/.exec(before)?.[0] ?? '';
  const start = caret - word.length;
  const result = (items: Completion[]): Completions | null => (items.length ? { start, end: caret, items: items.slice(0, MAX) } : null);

  if (start === 0 && /^\/[^/\s]*$/.test(word)) return result(commandsFor(chat, buffer, word.slice(1).toLowerCase()));
  if (word && /^\/(quote|raw) \S+$/i.test(before) && chat.client.commands) {
    const typed = word.toLowerCase();
    const names = [...chat.client.commands].filter((name) => name.startsWith(typed)).sort();
    return result(names.map((name) => ({ value: `${name.toUpperCase()} `, label: name.toUpperCase() })));
  }
  const options = optionsAt(chat, buffer, before, word, tab);
  if (options.length) return result(options);
  if (/^:[^\s:]{2,}$/.test(word)) {
    return result(searchEmoji(word.slice(1).replaceAll('_', ' '), MAX).map((e) => ({ value: `${e.char} `, label: `${e.char} ${i18n.$locale.peek() === 'de' ? e.de : e.en}` })));
  }
  if (word.length > 1 && chat.client.isChannel(word)) {
    const typed = word.toLocaleLowerCase();
    return result(chat.buffers.peek().filter((b) => b.kind === 'channel' && b.name.peek().toLocaleLowerCase().startsWith(typed)).map((b) => ({ value: `${b.name.peek()} `, label: b.name.peek() })));
  }
  return word.startsWith('@') || (tab && word) ? result(peopleFor(chat, buffer, word, start === 0)) : null;
}

/** The commands that begin with `typed`. */
function commandsFor(chat: Chat, buffer: Buffer, typed: string): Completion[] {
  const own = COMMANDS.filter((c) => c.name.startsWith(typed) && (!c.irc || chat.client.offers(c.irc))).map((c) => ({ value: `/${c.name}${c.args ? ' ' : ''}`, label: `/${c.name} ${c.args}`.trim(), hint: t(`commands.${c.name}`) }));
  const bots = offersIn(chat, buffer)
    .filter((o) => o.written.toLowerCase().startsWith(typed))
    .map((o) => ({ value: `/${o.written}${o.command.options.length ? ' ' : ''}`, label: `/${o.written} ${usage(o.command)}`.trim(), hint: `${o.command.description} · ${from(o)}` }));
  // Both have a place in the list, however many the client has.
  return [...own.slice(0, MAX - Math.min(bots.length, MAX / 2)), ...bots];
}

/** The people here whose name begins with `word`; with an `@` before it, the
 * name they show counts, too. `first`: the message begins with it. */
function peopleFor(chat: Chat, buffer: Buffer, word: string, first: boolean): Completion[] {
  const at = word.startsWith('@');
  const typed = word.slice(at ? 1 : 0).toLocaleLowerCase();
  const me = chat.client.fold(chat.client.nick.peek());
  // Whoever spoke last comes first.
  const spoke = new Map<string, number>();
  for (const line of buffer.lines.peek()) if (line.nick) spoke.set(chat.client.fold(line.nick), line.time);
  const nicks = buffer.kind === 'query' ? [buffer.name.peek()] : [...buffer.members.peek().values()].map((m) => m.nick);
  const named = nicks
    .filter((nick) => chat.client.fold(nick) !== me)
    .map((nick) => ({ nick, name: chat.profiles.displayName(nick), last: spoke.get(chat.client.fold(nick)) ?? 0 }))
    .filter((m) => m.nick.toLocaleLowerCase().startsWith(typed) || (at && m.name.toLocaleLowerCase().startsWith(typed)))
    .sort((a, b) => b.last - a.last || a.nick.localeCompare(b.nick, undefined, { sensitivity: 'base' }));
  return named.map(({ nick, name }) => ({ value: first ? `${nick}: ` : `${nick} `, label: nick, ...(name !== nick ? { hint: name } : {}) }));
}

let popups = 0;

/** Offer completions while typing in `input`. The returned handler gets
 * each key first and says whether it used it. */
export function attachCompletion(scope: Scope, chat: Chat, buffer: Buffer, input: HTMLTextAreaElement): { popup: HTMLElement; status: HTMLElement; key: (e: KeyboardEvent) => boolean } {
  const id = `complete-${++popups}`;
  const popup = h('ul', { class: 'options complete', id, role: 'listbox', 'aria-label': t('chat.suggestions'), hidden: true });
  const status = h('span', { class: 'sr-only', role: 'status' });
  input.setAttribute('aria-autocomplete', 'list');
  let open: Completions | null = null;
  let current = 0;

  const close = () => {
    if (!open) return;
    open = null;
    popup.hidden = true;
    status.textContent = '';
    input.removeAttribute('aria-activedescendant');
    input.removeAttribute('aria-controls');
  };
  const mark = () => {
    [...popup.children].forEach((row, i) => row.setAttribute('aria-selected', String(i === current)));
    input.setAttribute('aria-activedescendant', `${id}-${current}`);
  };
  const take = (completions: Completions, item: Completion) => {
    close();
    input.setRangeText(item.value, completions.start, completions.end, 'end');
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.focus();
  };
  const show = (completions: Completions | null) => {
    if (!completions) return close();
    open = completions;
    current = 0;
    popup.replaceChildren(
      ...completions.items.map((item, i) =>
        h(
          'li',
          // Not the focus from the text field.
          { class: 'option', role: 'option', id: `${id}-${i}`, onpointerdown: (e: Event) => e.preventDefault(), onclick: () => take(completions, item) },
          h('span', { class: 'option-name' }, item.label),
          item.hint ? h('span', { class: 'muted small' }, item.hint) : null,
        ),
      ),
    );
    popup.hidden = false;
    status.textContent = t('chat.suggestionCount', { count: completions.items.length });
    input.setAttribute('aria-controls', id);
    mark();
  };
  input.addEventListener('input', () => {
    const caret = input.selectionStart ?? input.value.length;
    // Only who types a command asks the bots.
    if (/^\/(?!\/)/.test(input.value) && buffer.kind !== 'server') chat.bots.want(chat.placeOf(buffer));
    show(caret === input.selectionEnd ? completionsAt(chat, buffer, input.value, caret) : null);
  });
  // The answers come while the command is being typed.
  scope.effect(() => {
    void chat.bots.known.value;
    if (document.activeElement === input && /^\/[^/\s]*$/.test(input.value)) show(completionsAt(chat, buffer, input.value, input.value.length));
  });
  const blur = () => close();
  input.addEventListener('blur', blur);
  // The list is for the word at the caret: elsewhere it is stale.
  const moved = () => !!open && (input.selectionStart !== open.end || input.selectionEnd !== open.end);
  const follow = () => {
    if (moved()) close();
  };
  for (const type of ['keyup', 'click', 'select']) input.addEventListener(type, follow);
  scope.onCleanup(close);

  /** Tab, while no list is open: complete, or offer what there is. */
  const start = (e: KeyboardEvent): boolean => {
    if (e.key !== 'Tab' || e.shiftKey || e.ctrlKey || e.altKey || e.metaKey) return false;
    const found = completionsAt(chat, buffer, input.value, input.selectionStart ?? 0, true);
    // Nothing to complete: Tab moves on, as everywhere.
    if (!found) return false;
    e.preventDefault();
    const [only] = found.items;
    if (found.items.length === 1 && only) take(found, only);
    else show(found);
    return true;
  };
  /** Enter or Tab in the open list; false when the key is not for it. */
  const choose = (e: KeyboardEvent, list: Completions): boolean => {
    const item = list.items[current];
    // A command typed out in full is sent, not completed.
    if (e.key === 'Enter' && item && list.start === 0 && input.value.trim() === item.value.trim()) {
      close();
      return false;
    }
    if (item) take(list, item);
    return true;
  };
  const key = (e: KeyboardEvent): boolean => {
    if (e.isComposing) return false;
    follow();
    if (!open) return start(e);
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      const { length } = open.items;
      current = (current + (e.key === 'ArrowDown' ? 1 : length - 1)) % length;
      mark();
    } else if ((e.key === 'Enter' || e.key === 'Tab') && !e.shiftKey) {
      if (!choose(e, open)) return false;
    } else if (e.key === 'Escape') {
      close();
    } else {
      return false;
    }
    e.preventDefault();
    e.stopPropagation();
    return true;
  };
  return { popup, status, key };
}
