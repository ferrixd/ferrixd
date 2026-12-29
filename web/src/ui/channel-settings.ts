/** What an operator can set for a channel: its topic, who gets in and who
 * may write, and the bans. */

import { formatDate, formatDateTime } from '../dates';
import { t } from '../i18n';
import { type Ban, LENGTHS, ban, bans, canEnd, lift, loadModes } from '../moderation';
import type { Buffer, Chat } from '../state';
import { botSection } from './channel-bots';
import { openSheet } from './dialog';
import { type Scope, h, icon } from './dom';

/** The switches, in this order (`docs/reference/modes.md`). */
const SWITCHES = ['i', 'm', 'M', 'n', 't', 's', 'p', 'C', 'c', 'E', 'W'] as const;
/** Their names, if the server has names: a letter can mean something else there. */
const NAMES: Record<string, (typeof SWITCHES)[number]> = {
  inviteonly: 'i', moderated: 'm', 'obsidianirc/regonlyspeak': 'M', noextmsg: 'n', topiclock: 't', secret: 's', private: 'p', noctcp: 'C', 'obsidianirc/nocolor': 'c', 'ferrix.chat/encrypted': 'E', 'ferrix.chat/nolinkpreviews': 'W',
};
/** Only offered to servers without names if they say they have them. */
const RARE = new Set<string>(['M', 'c', 'W']);
/** Not for operators of a channel, or not for most channels. */
const HIDDEN = new Set(['ferrix.chat/quiet', 'ferrix.chat/anonymous']);

/** The switches of this server: the letter, or the name if it has none
 * (`named`), and the label. Those we do not know are shown with their name. */
function switchesOf(chat: Chat, modes: ReadonlyMap<string, unknown>): { mode: string; named: boolean; label: string }[] {
  // (Encryption only where the server carries encrypted messages.)
  const useful = (mode: string | undefined) => mode !== 'E' || modes.has('E') || chat.encryption.policy.peek() !== 'off';
  const names = [...chat.client.modeNames].filter(([name, { type }]) => type === 4 && useful(NAMES[name]));
  // (Not every server has these, or as a switch.)
  const flags = chat.client.isupport.get('CHANMODES')?.split(',')[3] ?? '';
  const offered = SWITCHES.filter((mode) => useful(mode) && (!RARE.has(mode) || flags.includes(mode)));
  if (!names.length) return offered.map((mode) => ({ mode, named: false, label: t(`channel.mode_${mode}`) }));
  const order = (name: string) => (name in NAMES ? SWITCHES.indexOf(NAMES[name]!) : SWITCHES.length);
  return names
    .filter(([name]) => !HIDDEN.has(name))
    .sort(([a], [b]) => order(a) - order(b))
    .map(([name, { letter }]) => ({ mode: letter ?? name, named: !letter, label: name in NAMES ? t(`channel.mode_${NAMES[name]!}`) : name }));
}

interface ModeChange {
  mode: string;
  on: boolean;
  arg?: string;
}

/** Send these changes of modes, first those that set one. */
function sendModes(chat: Chat, channel: string, changes: readonly ModeChange[]): void {
  const sorted = [...changes.filter((c) => c.on), ...changes.filter((c) => !c.on)];
  // (The server ignores what is more than it takes at a time.)
  const most = Number(chat.client.isupport.get('MODES')) || 3;
  const letters = (sign: string, some: readonly ModeChange[]) => (some.length ? sign + some.map((c) => c.mode).join('') : '');
  for (let i = 0; i < sorted.length; i += most) {
    const some = sorted.slice(i, i + most);
    const change = letters('+', some.filter((c) => c.on)) + letters('-', some.filter((c) => !c.on));
    chat.client.send('MODE', [channel, change, ...some.flatMap((c) => c.arg ?? [])]);
  }
}

export async function openChannelSettings(chat: Chat, buffer: Buffer, owner: Scope): Promise<void> {
  await loadModes(chat, buffer);
  const { client } = chat;
  const name = buffer.name.peek();
  const modes = buffer.modes.peek();
  const max = Number(client.isupport.get('TOPICLEN')) || undefined;

  const topic = h('textarea', { id: 'channel-topic', rows: 2, ...(max ? { maxlength: max } : {}) });
  topic.value = buffer.topic.peek();
  const shown = switchesOf(chat, modes);
  const switches = new Map<string, HTMLInputElement>(shown.map(({ mode }) => [mode, h('input', { id: `channel-mode-${mode}`, type: 'checkbox', role: 'switch', checked: modes.has(mode) })]));
  const key = h('input', { id: 'channel-key', value: modes.get('k') ?? '', autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false', pattern: '[^\\s,:][^\\s,]*', title: t('channel.keyHelp') });
  const limit = h('input', { id: 'channel-limit', type: 'number', min: 1, step: 1, value: modes.get('l') ?? '' });

  const save = () => {
    const text = topic.value.replace(/\s*\n\s*/g, ' ').trim();
    if (text !== buffer.topic.peek()) client.send('TOPIC', [name, text]);
    const now = buffer.modes.peek();
    const changes: ModeChange[] = [...switches].filter(([mode, input]) => input.checked !== now.has(mode)).map(([mode, input]) => ({ mode, on: input.checked }));
    const wantedLimit = limit.value.trim();
    if (wantedLimit !== (now.get('l') ?? '')) changes.push({ mode: 'l', on: !!wantedLimit, ...(wantedLimit ? { arg: wantedLimit } : {}) });
    const newKey = key.value.trim();
    const oldKey = now.get('k');
    // (The old key goes first: a server may refuse a second one.)
    if (newKey !== (oldKey ?? '') && oldKey !== undefined) client.send('MODE', [name, '-k', oldKey || '*']);
    if (newKey && newKey !== oldKey) changes.push({ mode: 'k', on: true, arg: newKey });
    const named = new Set(shown.filter((s) => s.named).map((s) => s.mode));
    for (const { mode, on } of changes) if (named.has(mode)) client.send('PROP', [name, (on ? '+' : '-') + mode]);
    sendModes(chat, name, changes.filter((c) => !named.has(c.mode)));
  };

  const list = h('ul', { class: 'ban-list', 'aria-label': t('channel.bans') });
  const status = h('p', { class: 'muted small', role: 'status' });
  const entry = (b: Ban) => {
    const label = t('channel.liftBan', { who: b.who });
    const set = [t(b.mute ? 'channel.muted' : 'channel.banned'), b.by ? t('channel.bannedBy', { nick: b.by }) : '', b.at ? formatDate(b.at) : '', b.until ? t('channel.until', { time: formatDateTime(b.until) }) : ''].filter(Boolean).join(' · ');
    return h('li', {}, h('span', { class: 'ban-text' }, h('code', {}, b.who), h('span', { class: 'muted small' }, set)), h('button', { type: 'button', class: 'icon-button danger', title: label, 'aria-label': label, onclick: () => {
      lift(chat, buffer, [b]);
      void refresh();
    } }, icon('trash')));
  };

  const who = h('input', { id: 'channel-ban', autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false', required: true, 'aria-describedby': 'channel-ban-help' });
  const length = lengthSelect('channel-ban-length');
  const add = async (mute: boolean) => {
    if (!who.reportValidity()) return;
    await ban(chat, buffer, who.value.trim().replace(/\s.*$/, ''), { mute, minutes: Number(length.value) || undefined });
    who.value = '';
    await refresh();
  };

  const field = (input: HTMLInputElement, label: string, help?: string) => h('div', { class: 'field' }, h('label', { for: input.id }, label), input, help ? h('p', { class: 'muted small' }, help) : null);
  const form = h(
    'form',
    {
      onsubmit: (e: Event) => {
        e.preventDefault();
        save();
        sheet.close();
      },
    },
    h('div', { class: 'field' }, h('label', { for: 'channel-topic' }, t('channel.topic')), topic),
    ...shown.map(({ mode, label }) => {
      const input = switches.get(mode)!;
      return h('div', { class: 'field switch' }, input, h('label', { for: input.id }, label, ' ', h('span', { class: 'muted small' }, label === mode ? '' : `+${mode}`)));
    }),
    field(key, t('channel.key'), t('channel.keyHelp')),
    field(limit, t('channel.limit')),
    h('div', { class: 'row end' }, h('button', { type: 'submit', class: 'primary' }, icon('check'), t('channel.save'))),
  );
  const banSection = h(
    'section',
    { 'aria-labelledby': 'channel-bans' },
    h('h3', { id: 'channel-bans' }, t('channel.bans')),
    status,
    list,
    h('form', { onsubmit: (e: Event) => {
      e.preventDefault();
      void add(false);
    } }, h('div', { class: 'field' }, h('label', { for: 'channel-ban' }, t('channel.addBan')), h('div', { class: 'row' }, who, canEnd(chat) ? length : null, h('button', { type: 'submit' }, t('moderation.ban')), h('button', { type: 'button', onclick: () => void add(true) }, t('moderation.mute'))), h('p', { class: 'muted small', id: 'channel-ban-help' }, t('channel.banHelp')))),
  );
  const sheet = openSheet(t('channel.heading', { channel: name }), 'channel-settings', ({ scope }) => [form, botSection(chat, buffer, scope), banSection], owner);
  let open = true;
  sheet.scope.onCleanup(() => (open = false));

  async function refresh(): Promise<void> {
    if (!list.childElementCount) status.textContent = t('channels.loading');
    const found = await bans(chat, buffer);
    if (!open) return;
    list.replaceChildren(...found.map(entry));
    status.textContent = found.length ? '' : t('channel.noBans');
  }
  void refresh();
}

/** How long a ban or mute lasts, in minutes; empty: until somebody lifts it. */
function lengthSelect(id: string): HTMLSelectElement {
  return h('select', { id, 'aria-label': t('moderation.length') }, h('option', { value: '' }, t('moderation.forever')), ...LENGTHS.map((minutes) => h('option', { value: String(minutes) }, t(`moderation.minutes${minutes}`))));
}

/** Ask whether to ban or mute somebody, and for how long; `act` gets the
 * minutes, or undefined for a ban without an end. */
export function askToBan(question: string, action: string, act: (minutes?: number) => void, owner?: Scope): void {
  const length = lengthSelect('ban-length');
  openSheet(
    action,
    'ask-ban',
    ({ close }) => [
      h('p', {}, question),
      h(
        'form',
        {
          onsubmit: (e: Event) => {
            e.preventDefault();
            close();
            act(Number(length.value) || undefined);
          },
        },
        h('div', { class: 'field' }, h('label', { for: length.id }, t('moderation.length')), length),
        h('div', { class: 'row end' }, h('button', { type: 'button', class: 'ghost', onclick: close }, t('chat.cancel')), h('button', { type: 'submit', class: 'danger' }, action)),
      ),
    ],
    owner,
  );
}

/** Ask for the key of `channel`; `answer` gets it, or null. */
export function askForKey(channel: string, answer: (key: string | null) => void, owner: Scope): void {
  const input = h('input', { id: 'join-key', required: true, autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false', autofocus: true });
  let given: string | null = null;
  const sheet = openSheet(
    t('channel.keyHeading', { channel }),
    'ask-key',
    ({ close }) => [
      h('p', {}, t('channel.keyWanted', { channel })),
      h(
        'form',
        {
          onsubmit: (e: Event) => {
            e.preventDefault();
            given = input.value.trim() || null;
            close();
          },
        },
        h('div', { class: 'field' }, h('label', { for: 'join-key' }, t('channel.key')), input),
        h('div', { class: 'row end' }, h('button', { type: 'button', onclick: close }, t('channel.keyGiveUp')), h('button', { type: 'submit', class: 'primary' }, t('channel.keyJoin'))),
      ),
    ],
    owner,
  );
  sheet.scope.onCleanup(() => answer(given));
}
