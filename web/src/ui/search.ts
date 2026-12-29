/**
 * Message search (Ctrl+Shift+F): the server searches the channels one is in
 * and one's own conversations. A result opens where it stands in the
 * conversation, or, when that part is not loaded, with the messages around
 * it here in the dialog.
 */

import { signal } from '@bquery/bquery/reactive';

import { formatDateTime } from '../dates';
import { t } from '../i18n';
import type { Message } from '../irc/message';
import { SEARCH_LIMIT, parseSearch, searchAttributes, searchAvailable } from '../search';
import type { Buffer, Chat, Line } from '../state';
import { openSheet } from './dialog';
import { cryptText } from './encryption';
import { type Scope, h, icon } from './dom';
import { previewText } from './format';
import { nickColour } from './messages';

/** Messages shown around a result. */
const CONTEXT = 21;

/** `text` with the parts that match `words` marked. */
function marked(text: string, words: string[]): Node[] {
  const wanted = words.filter(Boolean).map((w) => w.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
  if (!wanted.length) return [document.createTextNode(text)];
  return text.split(new RegExp(`(${wanted.join('|')})`, 'gi')).map((part, i) => (i % 2 ? h('mark', {}, part) : document.createTextNode(part)));
}

/** The readable messages in the server's `answer`, with the conversation each
 * belongs to. */
function plainFinds(chat: Chat, answer: readonly Message[]): { name: string; line: Line }[] {
  const found = answer.filter((m) => m.command === 'PRIVMSG' || m.command === 'NOTICE').reverse();
  return found.flatMap((m) => {
    const [line] = chat.historyLines([m]);
    // (Of an encrypted one the server only knows the stand-in.)
    if (!line || line.crypt) return [];
    // The conversation a private message belongs to is its other side.
    const target = m.params[0] ?? '';
    return [{ name: chat.client.isChannel(target) || line.self ? target : line.nick, line }];
  });
}

/** What the server finds, or why there is no answer. */
async function searchServer(client: Chat['client'], query: ReturnType<typeof parseSearch>): Promise<{ answer: Message[]; failure: string }> {
  if (!searchAvailable(client)) return { answer: [], failure: '' };
  let lost = false;
  const answer = await client.request('SEARCH', [searchAttributes(query)], {}, { quiet: true, lost: () => (lost = true) });
  const refusal = answer.find((m) => m.command === 'FAIL');
  // (No answer is not the same as no match.)
  return { answer, failure: refusal?.params.at(-1) ?? (refusal || lost ? t('search.failed') : '') };
}

function foundText(count: number): string {
  if (!count) return t('search.none');
  if (count >= SEARCH_LIMIT) return t('search.many', { count });
  return t(count === 1 ? 'search.one' : 'search.count', { count });
}

export function openSearch(chat: Chat, active: Buffer, owner: Scope, initial = ''): void {
  const { client } = chat;
  const input = h('input', { type: 'search', id: 'search-text', autocomplete: 'off', spellcheck: 'false', value: initial, 'aria-describedby': 'search-help', autofocus: true });
  const here = signal(active.kind !== 'server');
  const status = h('p', { class: 'muted small', role: 'status' });
  const results = h('ol', { class: 'search-results', 'aria-label': t('search.results') });
  const context = h('div', { class: 'search-context', hidden: true, tabindex: '-1' });
  const more = h('p', { class: 'muted small', hidden: true });
  let run = 0;

  openSheet(t('search.heading'), 'search', ({ scope, close }) => {
    /** Go to the message in its conversation, if it is loaded there. */
    const jump = (buffer: Buffer | undefined, line: Line): boolean => {
      if (!buffer?.lines.peek().some((l) => l.msgid === line.msgid)) return false;
      close();
      chat.select(chat.key(buffer.name.peek()));
      buffer.jump.value = line.msgid ?? null;
      return true;
    };

    const row = (name: string, line: Line, words: string[], open?: () => void) => {
      const content = [
        h('span', { class: 'result-head' }, h('strong', { class: `c${nickColour(line.nick)}` }, chat.profiles.displayName(line.nick)), h('span', { class: 'muted small' }, name), h('time', { class: 'muted small', datetime: new Date(line.time).toISOString() }, formatDateTime(line.time))),
        h('span', { class: 'result-text' }, ...marked(line.crypt && line.crypt.state !== 'open' ? cryptText(line.crypt) : line.voice ? t('voice.message') : previewText(line.text, true, 400), words)),
      ];
      return h('li', {}, open ? h('button', { type: 'button', class: 'result', onclick: open }, ...content) : h('div', { class: 'result' }, ...content));
    };

    const showContext = async (name: string, line: Line) => {
      const mine = ++run;
      status.textContent = t('search.loading');
      const messages = await client.request('CHATHISTORY', ['AROUND', name, `msgid=${line.msgid}`, String(CONTEXT)], {}, { quiet: true });
      if (mine !== run || !scope.alive) return;
      const lines = await chat.readable(name, chat.historyLines(messages));
      if (mine !== run || !scope.alive) return;
      if (!lines.length) {
        status.textContent = t('search.failed');
        return;
      }
      status.textContent = '';
      const list = h('ol', { class: 'search-results', 'aria-label': t('search.context', { target: name }) });
      for (const l of lines) {
        const item = row('', l, []);
        if (l.msgid === line.msgid) item.classList.add('found');
        list.append(item);
      }
      context.replaceChildren(
        h('button', { type: 'button', class: 'link', onclick: () => {
          context.hidden = true;
          results.hidden = false;
          results.querySelector<HTMLElement>(`[data-msgid="${CSS.escape(line.msgid ?? '')}"] button`)?.focus();
        } }, t('search.back')),
        h('p', { class: 'muted small' }, t('search.context', { target: name })),
        list,
      );
      results.hidden = true;
      context.hidden = false;
      context.focus();
      list.querySelector('.found')?.scrollIntoView({ block: 'center' });
    };

    /** Get ready for a new search. Returns whether there is one to do. */
    const begin = (nothing: boolean): boolean => {
      context.hidden = more.hidden = true;
      results.hidden = false;
      if (nothing) results.replaceChildren();
      const offline = client.state.peek() !== 'connected';
      status.textContent = nothing ? '' : t(offline ? 'upgrade.offline' : 'search.loading');
      return !nothing && !offline;
    };

    const show = (found: readonly { name: string; line: Line }[], words: string[]) => {
      const rows = found.map(({ name, line }) => {
        const item = row(name, line, words, () => {
          if (!jump(chat.find(name), line)) void showContext(name, line);
        });
        item.dataset.msgid = line.msgid ?? '';
        return item;
      });
      results.replaceChildren(...rows);
      status.textContent = foundText(rows.length);
    };

    /** `remote`: ask the server also for words that may stand in encrypted
     * messages. */
    const search = async (remote = false) => {
      const query = parseSearch(input.value);
      const mine = ++run;
      if (!begin(!query.text && !query.from)) return;
      if (!query.in && here.peek()) query.in = active.name.peek();
      const where = query.in ? chat.conversation(query.in) : undefined;
      // What one looks for tells what encrypted messages are about.
      const spared = !remote && !!query.text && searchAvailable(client) && (await chat.encryption.maybeSecrets(where));
      if (mine !== run || !scope.alive) return;
      const { answer, failure } = spared ? { answer: [], failure: '' } : await searchServer(client, query);
      if (mine !== run || !scope.alive) return;
      if (failure) {
        results.replaceChildren();
        status.textContent = failure;
        return;
      }
      const words = query.text.split(/\s+/);
      // What was encrypted is only found here.
      const secret = await chat.encryption.search(words, query.from, where, SEARCH_LIMIT);
      if (mine !== run || !scope.alive) return;
      const all = [...plainFinds(chat, answer), ...secret.map(({ name, kept }) => ({ name, line: chat.keptLine(kept) }))];
      show(all.sort((a, b) => b.line.time - a.line.time).slice(0, SEARCH_LIMIT), words);
      more.hidden = !spared;
    };

    const form = h(
      'form',
      { class: 'row', role: 'search', onsubmit: (e: Event) => { e.preventDefault(); void search(); } },
      h('label', { class: 'sr-only', for: 'search-text' }, t('search.label')),
      input,
      h('button', { type: 'submit', class: 'primary' }, icon('search'), t('search.button')),
    );
    more.replaceChildren(t('search.spared'), ' ', h('button', { type: 'button', class: 'link', onclick: () => void search(true) }, t('search.askServer')));
    const only = h('input', { type: 'checkbox', id: 'search-here', checked: here.peek() });
    only.addEventListener('change', () => {
      here.value = only.checked;
      if (input.value.trim()) void search();
    });
    const field = active.kind === 'server' ? null : h('div', { class: 'field inline' }, only, h('label', { for: 'search-here' }, t('search.here', { target: active.name.peek() })));
    if (!searchAvailable(client) && chat.encryption.status.peek() !== 'ready') return [h('p', { class: 'hint' }, icon('alert'), t('search.unavailable'))];
    if (initial) queueMicrotask(() => void search());
    return [form, field, h('p', { class: 'muted small', id: 'search-help' }, t('search.help')), status, more, results, context];
  }, owner);
  input.focus();
}
