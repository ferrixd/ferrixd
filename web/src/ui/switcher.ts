/**
 * The conversation switcher (Ctrl+K): type a part of a name to go to a
 * channel or conversation, join a channel or write to someone. Without
 * text, unread conversations come first.
 */

import { t } from '../i18n';
import type { Buffer, Chat } from '../state';
import { openSheet } from './dialog';
import { type Scope, h, icon } from './dom';
import { type Option, optionList } from './listbox';

/** How well `name` answers `typed`: lower is better, null not at all. */
export function matchRank(name: string, typed: string): number | null {
  const n = name.toLocaleLowerCase().replace(/^[#&+!]+/, '');
  const q = typed.toLocaleLowerCase().replace(/^[#&+!@]+/, '');
  if (!q) return 0;
  if (n === q) return 0;
  if (n.startsWith(q)) return 1;
  if (n.includes(q)) return 2;
  // The letters in order, as in "gnrl" for "general".
  let at = 0;
  for (const c of n) if (c === q[at]) at++;
  return at === q.length ? 3 : null;
}

const weight = (b: Buffer) => (b.highlights.peek() || (b.kind === 'query' && b.unread.peek()) ? 0 : b.unread.peek() ? 1 : 2);

export function openSwitcher(chat: Chat, owner: Scope, done: () => void): void {
  const input = h('input', { type: 'text', class: 'switcher-input', placeholder: t('switcher.placeholder'), 'aria-label': t('switcher.placeholder'), autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false', autofocus: true });
  const { list, show } = optionList(input, 'switcher-list', t('switcher.heading'));
  const none = h('p', { class: 'muted empty-note', role: 'status' });
  const sheet = openSheet(t('switcher.heading'), 'switcher', () => [input, list, none, h('p', { class: 'muted small switcher-hint' }, t('switcher.hint'))], owner);
  const go = (act: () => void) => () => {
    sheet.close();
    act();
    done();
  };
  const refresh = () => {
    const typed = input.value.trim();
    const active = chat.active.peek();
    const found = chat.buffers
      .peek()
      .map((buffer) => ({ buffer, name: buffer.kind === 'server' ? t('nav.server') : buffer.name.peek() }))
      .map((entry) => ({ ...entry, rank: matchRank(entry.name, typed) }))
      .filter((entry): entry is typeof entry & { rank: number } => entry.rank !== null)
      .sort((a, b) => a.rank - b.rank || weight(a.buffer) - weight(b.buffer));
    const options: Option[] = found.map(({ buffer, name }) => {
      const unread = buffer.unread.peek();
      const key = chat.key(buffer.name.peek());
      return {
        id: key,
        content: [
          icon(buffer.kind === 'channel' ? 'hash' : buffer.kind === 'query' ? 'at' : 'server'),
          h('span', { class: 'option-name' }, name),
          ...(key === active ? [h('span', { class: 'muted small' }, t('switcher.current'))] : []),
          ...(unread ? [h('span', { class: `badge${weight(buffer) === 0 ? ' mention' : ''}` }, t('switcher.unread', { count: unread }))] : []),
        ],
        pick: go(() => chat.select(key)),
      };
    });
    const word = typed.split(/\s+/)[0] ?? '';
    const bare = word.replace(/^@/, '');
    if (word && !found.some((f) => f.name.toLocaleLowerCase() === word.toLocaleLowerCase())) {
      const channel = chat.client.isChannel(word) ? word : `#${word}`;
      if (!word.startsWith('@') && !found.some((f) => f.name.toLocaleLowerCase() === channel.toLocaleLowerCase())) {
        options.push({ id: 'join', content: [icon('plus'), h('span', { class: 'option-name' }, t('switcher.join', { channel }))], pick: go(() => chat.join(channel)) });
      }
      if (bare && !chat.client.isChannel(word)) {
        options.push({ id: 'message', content: [icon('at'), h('span', { class: 'option-name' }, t('switcher.message', { nick: bare }))], pick: go(() => chat.openQuery(bare)) });
      }
    }
    none.textContent = options.length ? '' : t('switcher.none');
    show(options);
  };
  input.addEventListener('input', refresh);
  refresh();
  input.focus();
}
