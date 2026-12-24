/** The channels of the network: search them and join one with a click. */

import { t } from '../i18n';
import type { Message } from '../irc/message';
import type { Chat } from '../state';
import { openSheet } from './dialog';
import { type Scope, h, icon } from './dom';
import { previewText } from './format';

/** With more channels than this, the server searches them, not the client. */
export const LIST_MAX = 1000;
/** Channels shown at once: a longer list is to be searched. */
const SHOWN = 200;
/** On a large network, only channels with more people than this come up
 * without a search. */
const POPULAR = 10;

interface Entry {
  name: string;
  people: number;
  topic: string;
}

function entriesOf(answer: readonly Message[]): Entry[] {
  return answer
    .filter((m) => m.command === '322')
    .map(({ params: [, name = '', people = '', topic = ''] }) => ({ name, people: Number(people) || 0, topic: previewText(topic, false, 300) }))
    .sort((a, b) => b.people - a.people || a.name.localeCompare(b.name));
}

/** What `typed` stands for in a `LIST` mask (which knows `*` and `?`). */
function maskOf(typed: string): string {
  const word = typed.replace(/[\s,]+/g, '*');
  return /[*?]/.test(word) ? word : `*${word}*`;
}

export function openChannels(chat: Chat, owner: Scope, done: () => void = () => undefined, text = ''): void {
  const { client } = chat;
  const ask = (command: string, params: string[]) => client.request(command, params, {}, { quiet: true, timeoutMs: 60_000 });
  const input = h('input', { type: 'search', value: text, placeholder: t('channels.search'), 'aria-label': t('channels.search'), autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false', autofocus: true });
  const status = h('p', { class: 'muted small', role: 'status' });
  const list = h('ul', { class: 'channel-list' });

  const sheet = openSheet(t('channels.heading'), 'channels', () => [input, status, list], owner);
  let open = true;
  sheet.scope.onCleanup(() => (open = false));

  let all: Entry[] = [];
  /** The server searches: there are too many to fetch them all. */
  let large = false;
  let asked = 0;

  const show = (entries: readonly Entry[]) => {
    list.replaceChildren(
      ...entries.slice(0, SHOWN).map((entry) => {
        const joined = chat.find(entry.name)?.joined.peek();
        return h(
          'li',
          {},
          h(
            'button',
            {
              type: 'button',
              class: 'channel-entry',
              onclick: () => {
                sheet.close();
                if (joined) chat.select(chat.key(entry.name));
                else chat.join(entry.name);
                done();
              },
            },
            icon('hash'),
            h('span', { class: 'channel-text' }, h('strong', {}, entry.name), entry.topic ? h('span', { class: 'muted small' }, entry.topic) : null),
            joined ? h('span', { class: 'muted small' }, t('channels.joined')) : null,
            h('span', { class: 'badge', title: t('channels.people', { count: entry.people }) }, h('span', { class: 'sr-only' }, t('channels.people', { count: entry.people })), h('span', { 'aria-hidden': 'true' }, String(entry.people))),
          ),
        );
      }),
    );
    const more = entries.length > SHOWN;
    status.textContent = !entries.length ? t('channels.none') : t(more ? 'channels.more' : large && !input.value.trim() ? 'channels.popular' : 'channels.count', { count: entries.length, shown: SHOWN });
  };

  const load = async () => {
    const turn = ++asked;
    const typed = input.value.trim();
    status.textContent = t('channels.loading');
    const answer = await ask('LIST', large ? [typed ? maskOf(typed) : `>${POPULAR}`] : []);
    if (!open || turn !== asked) return;
    all = entriesOf(answer);
    refresh();
  };
  const refresh = () => {
    const words = input.value.toLocaleLowerCase().split(/\s+/).filter(Boolean);
    show(large ? all : all.filter((e) => words.every((w) => `${e.name} ${e.topic}`.toLocaleLowerCase().includes(w))));
  };
  let timer: ReturnType<typeof setTimeout> | undefined;
  sheet.scope.onCleanup(() => clearTimeout(timer));
  input.addEventListener('input', () => {
    clearTimeout(timer);
    if (large) timer = setTimeout(() => void load(), 300);
    else if (all.length) refresh();
  });

  if (client.state.peek() !== 'connected') {
    status.textContent = t('upgrade.offline');
    return;
  }
  status.textContent = t('channels.loading');
  void ask('LUSERS', []).then((answer) => {
    if (!open) return;
    large = Number(answer.find((m) => m.command === '254')?.params[1]) > LIST_MAX;
    void load();
  });
}
