/**
 * Who is in the channel: operators first, then by name, and to be searched.
 * Only the rows in view exist, so a channel with thousands of people is as
 * quick as a small one.
 */

import { signal } from '@bquery/bquery/reactive';

import { t } from '../i18n';
import type { Buffer, Chat, Member } from '../state';
import { Scope, h } from './dom';
import { nickColour, place } from './messages';
import { avatar } from './profile';

/** Height of a row in pixels (`--member-row`). */
const ROW = 46;
/** Rows drawn above and below the ones in view. */
const SPARE = 8;
/** From this many people on there is a search field. */
const SEARCH_FROM = 10;

const byName = new Intl.Collator(undefined, { sensitivity: 'base' });

function rank(member: Member, prefixes: string): number {
  const at = member.prefix ? prefixes.indexOf(member.prefix[0] ?? '') : -1;
  return at === -1 ? prefixes.length : at;
}

/** The member list of the conversation shown. `open` shows somebody's card. */
export function memberList(scope: Scope, chat: Chat, active: () => Buffer, open: (nick: string, buffer: Buffer) => void): HTMLElement {
  const { client } = chat;
  const count = h('h2', {});
  const search = h('input', { type: 'search', class: 'members-search', placeholder: t('members.search'), 'aria-label': t('members.search'), autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false' });
  const none = h('p', { class: 'muted small empty-note', role: 'status' });
  const list = h('ul', { class: 'members-list' });
  const scroller = h('div', { class: 'members-scroll' }, none, list);
  const typed = signal('');
  /** The first row in view and how many fit. */
  const view = signal({ first: 0, rows: 20 });

  const look = () => {
    const first = Math.floor(scroller.scrollTop / ROW);
    const rows = Math.ceil((scroller.clientHeight || 20 * ROW) / ROW);
    const old = view.peek();
    if (old.first !== first || old.rows !== rows) view.value = { first, rows };
  };
  scroller.addEventListener('scroll', look, { passive: true });
  if (typeof ResizeObserver === 'function') {
    const sizes = new ResizeObserver(look);
    sizes.observe(scroller);
    scope.onCleanup(() => sizes.disconnect());
  }
  search.addEventListener('input', () => {
    typed.value = search.value.trim().toLocaleLowerCase();
    scroller.scrollTop = 0;
    look();
  });

  /** Everybody who is to be listed, in order. */
  let sorted: { buffer: Buffer; members: ReadonlyMap<string, Member>; text: string; found: Member[] } | null = null;
  const found = (buffer: Buffer): Member[] => {
    const members = buffer.members.value;
    const text = typed.value;
    if (sorted?.buffer === buffer && sorted.members === members && sorted.text === text) return sorted.found;
    const prefixes = (client.isupport.get('PREFIX') ?? '(ov)@+').split(')')[1] ?? '@+';
    const matches = (m: Member) => !text || m.nick.toLocaleLowerCase().includes(text) || chat.profiles.displayName(m.nick).toLocaleLowerCase().includes(text);
    const result = [...members.values()].filter(matches).sort((a, b) => rank(a, prefixes) - rank(b, prefixes) || byName.compare(a.nick, b.nick));
    sorted = { buffer, members, text, found: result };
    return result;
  };

  const rows = new Map<string, { sig: string; el: HTMLElement; scope: Scope }>();
  scope.onCleanup(() => rows.forEach((row) => row.scope.dispose()));
  const row = (buffer: Buffer, m: Member): HTMLElement => {
    const key = client.fold(m.nick);
    const p = chat.profiles.all.value.get(key) ?? {};
    const name = p['display-name']?.trim() || m.nick;
    const sig = JSON.stringify([m.nick, m.prefix, m.away, name, p.status]);
    const old = rows.get(key);
    if (old?.sig === sig) return old.el;
    old?.scope.dispose();
    const own = new Scope();
    const el = h(
      'li',
      { class: m.away ? 'away' : '' },
      h(
        'button',
        { type: 'button', class: `member c${nickColour(m.nick)}`, title: m.away ? `${m.nick} (${t('chat.away')})` : m.nick, onclick: () => open(m.nick, buffer) },
        h('span', { class: 'presence' }, avatar(own, chat, m.nick, 'sm')),
        h(
          'span',
          { class: 'member-text' },
          h('span', { class: 'member-name' }, m.prefix ? h('span', { class: 'prefix', title: m.prefix }, m.prefix.slice(0, 1)) : null, name),
          p.status ? h('span', { class: 'member-status' }, p.status) : null,
        ),
      ),
    );
    const focused = old?.el.contains(document.activeElement);
    old?.el.replaceWith(el);
    if (focused) el.querySelector('button')?.focus();
    rows.set(key, { sig, el, scope: own });
    return el;
  };

  let shown: Buffer | null = null;
  scope.effect(() => {
    const buffer = active();
    if (buffer !== shown) {
      shown = buffer;
      search.value = '';
      typed.value = '';
      scroller.scrollTop = 0;
      look();
    }
    const { size } = buffer.members.value;
    const all = found(buffer);
    count.textContent = `${t('nav.members')} (${size})`;
    search.hidden = size < SEARCH_FROM;
    none.textContent = typed.value && !all.length ? t('members.none') : '';
    none.hidden = !none.textContent;
    list.style.height = `${all.length * ROW}px`;
    const { first, rows: fit } = view.value;
    const from = Math.max(0, Math.min(first, all.length - fit) - SPARE);
    const visible = all.slice(from, from + fit + 2 * SPARE);
    const keys = new Set(visible.map((m) => client.fold(m.nick)));
    for (const [key, { el, scope: own }] of rows) {
      if (keys.has(key)) continue;
      own.dispose();
      el.remove();
      rows.delete(key);
    }
    place(list, visible.map((m, i) => {
      const el = row(buffer, m);
      el.style.top = `${(from + i) * ROW}px`;
      el.setAttribute('aria-setsize', String(all.length));
      el.setAttribute('aria-posinset', String(from + i + 1));
      return el;
    }));
    chat.presence.members(buffer, visible.map((m) => m.nick));
  });
  return h('aside', { class: 'members', id: 'members', 'aria-label': t('nav.members') }, count, search, scroller);
}
