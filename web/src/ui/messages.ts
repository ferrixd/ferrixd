/**
 * The message list (incremental rendering, infinite history scroll, read
 * markers, replies, reactions, redaction) and the composer (multiline,
 * replies, typing notifications, uploads, voice messages).
 */

import { signal } from '@bquery/bquery/reactive';

import { dayOf, formatDateTime, formatDay, formatTime } from '../dates';
import { saveDraft, savedDraft } from '../drafts';
import { t } from '../i18n';
import type { Buffer, Chat, Line, Outgoing } from '../state';
import { isMessage } from '../state';
import { ban, kick, minutesOf, setStatus, unban } from '../moderation';
import { type LinkPreview, previewedLink, showPreviews } from '../preview';
import { externalMedia } from '../trust';
import type { UploadTarget } from '../upload';
import { VOICE_TAG, encodeVoice, voiceMime } from '../voice';
import { COMMANDS, attachCompletion, isOwnCommand } from './complete';
import { Scope, h, icon } from './dom';
import { cryptMark, cryptText, encryptionNote } from './encryption';
import { closeEmojiPicker, insertAtCaret, openEmojiPicker } from './emoji';
import { previewText, previews, previewsOf, renderText } from './format';
import { stepsOf } from './steps';
import { avatar, openProfileCard } from './profile';
import { startUpload, uploadList, uploading } from './uploads';
import { startRecording } from './voice';

const QUICK_REACTIONS = ['👍', '❤️', '😂', '😮', '😢', '🎉'];
/** Messages by the same nick within this window are grouped. */
const GROUP_MS = 5 * 60 * 1000;

/** Unsent text per buffer: a composer rebuilt (another buffer shown and
 * back, or the whole view after a language change) starts from it. */
const drafts = new WeakMap<Buffer, string>();
/** Whether leaving the page now would lose something the user has not sent
 * from one of `buffers`: a text in a composer that is not open, an upload. */
export function hasUnsent(buffers: readonly Buffer[]): boolean {
  return uploading() || buffers.some((buffer) => Boolean(drafts.get(buffer)));
}
/** The open composer of each buffer, to give it a message back that did
 * not go out (the one it was typed in may have closed since). */
const composers = new WeakMap<Buffer, { restore: (text: string) => boolean; add: (text: string) => void }>();

/** A stable colour slot (0–11) for a nick. */
export function nickColour(nick: string): number {
  let hash = 0;
  for (const c of nick.toLowerCase()) hash = (hash * 31 + c.charCodeAt(0)) >>> 0;
  return hash % 12;
}

/** A message longer than this (or of more lines) starts folded. */
const FOLD_CHARS = 3000;
const FOLD_LINES = 25;
/** New messages read out one by one; more of them only as a number. */
const ANNOUNCE_MAX = 3;

/** Where each conversation was scrolled to when it was left: the message at
 * the top of the view and how far it was scrolled past. */
const positions = new WeakMap<Buffer, { key: string; offset: number }>();

/** Make `parent`'s children `wanted`, moving and inserting only what
 * differs: rows that stay keep their focus, players and layout. */
export function place(parent: HTMLElement, wanted: readonly HTMLElement[]): void {
  const keep = new Set<Node>(wanted);
  // (A copy: `childNodes` changes as children go.)
  for (const child of Array.from(parent.childNodes)) if (!keep.has(child)) child.remove();
  let at = parent.firstChild;
  for (const node of wanted) {
    if (node === at) at = at.nextSibling;
    else parent.insertBefore(node, at);
  }
}

/** Whether `line` goes on with what `prev` said, without a head of its own. */
function continues(prev: Line | undefined, line: Line): boolean {
  if (!prev || !isMessage(prev.kind) || !isMessage(line.kind)) return false;
  // (The head says how a message was encrypted.)
  if (prev.crypt?.state !== line.crypt?.state || prev.crypt?.trust !== line.crypt?.trust) return false;
  return prev.nick === line.nick && !prev.whisper === !line.whisper && line.time - prev.time < GROUP_MS && !line.replyTo;
}

/** Whether `line`, after `prev`, is the first one not read up to `marker`. */
function startsUnread(prev: Line, line: Line, marker: number): boolean {
  return marker > 0 && prev.time <= marker && line.time > marker && !line.self && isMessage(line.kind);
}

/** What besides its line decides how a row looks. */
interface Look {
  markdown: boolean;
  external: unknown;
  /** The user is an operator here. */
  moderating: boolean;
  /** The conversation is encrypted. */
  encrypted: boolean;
}

export interface ComposerState {
  replyTo: ReturnType<typeof signal<Line | null>>;
}

export interface MessageContext {
  /** Open the list of channels (`/list`). */
  channels?: (text: string) => void;
  chat: Chat;
  showEvents: () => boolean;
  /** Whether message text is formatted as Markdown. */
  markdown: () => boolean;
  canUpload: () => boolean;
  uploadTarget: () => UploadTarget | null;
  /** Open the message search (`/search`) or the list of shortcuts (`/help`),
   * or the bots of the channel (`/bots`). */
  search?: (text: string) => void;
  help?: () => void;
  bots?: () => void;
}

/** What the server says about the link in `text`. */
function previewCard(preview: LinkPreview, text: string, scope: Scope): HTMLElement {
  const holder = h('div', { class: 'link-preview-holder' });
  scope.effect(() => {
    holder.replaceChildren();
    if (!showPreviews.value) return;
    const url = previewedLink(text);
    const words = h(
      'div',
      { class: 'link-preview-text' },
      url ? h('a', { href: url, target: '_blank', rel: 'noopener noreferrer' }, preview.title) : h('strong', {}, preview.title),
      preview.snippet ? h('p', {}, preview.snippet) : null,
    );
    const card = h('div', { class: 'link-preview' }, words);
    if (preview.image) {
      const image = h('img', { src: preview.image, alt: '', loading: 'lazy' });
      // (It is deleted after some time.)
      image.addEventListener('error', () => image.remove());
      card.append(image);
    }
    holder.append(card);
  });
  return holder;
}

function eventText(line: Line): string {
  const p = { nick: line.nick, text: line.text };
  switch (line.kind) {
    case 'join':
      return t('chat.joined', p);
    case 'part':
      return t('chat.parted', p) + (line.text ? ` (${line.text})` : '');
    case 'quit':
      return t('chat.quit', p) + (line.text ? ` (${line.text})` : '');
    case 'kick':
      return t('chat.kicked', p);
    case 'nick':
      return t('chat.nickChange', p);
    case 'topic':
      return t('chat.topicChange', p);
    case 'mode':
      return t('chat.modeChange', p);
    default:
      return line.text;
  }
}

/** Build the message pane for `buffer`. */
export function messagePane(scope: Scope, ctx: MessageContext, buffer: Buffer): HTMLElement {
  const { chat } = ctx;
  const replyTo = signal<Line | null>(null);
  // Not a live region itself (loading history would be read out): new
  // messages are announced on their own, below.
  const list = h('ol', { class: 'lines', 'aria-label': t('chat.messages') });
  const announcer = h('div', { class: 'sr-only', 'aria-live': 'polite' });
  const scroller = h('div', { class: 'scroller', id: 'messages', tabindex: '0' });
  const older = h('button', { class: 'link', type: 'button', onclick: () => chat.loadOlder(buffer) }, t('chat.loadOlder'));
  const top = h('div', { class: 'history-top' });
  // Below the last line while newer ones are not loaded.
  const bottom = h('div', { class: 'history-bottom' });
  scroller.append(top, list, bottom);
  const loadingNote = () => h('p', { class: 'muted loading-note', role: 'status' }, h('span', { class: 'spinner', 'aria-hidden': 'true' }), t('chat.loadingHistory'));
  scope.effect(() => {
    bottom.hidden = buffer.newer.value === null;
    const busy = buffer.loadingHistory.value;
    const failed = buffer.historyFailed.value;
    if (bottom.hidden) bottom.replaceChildren();
    else if (busy) bottom.replaceChildren(loadingNote());
    else {
      const load = h('button', { class: 'link', type: 'button', onclick: () => chat.loadNewer(buffer) }, t(failed ? 'chat.tryAgain' : 'chat.loadNewer'));
      bottom.replaceChildren(failed ? h('p', { class: 'loading-note', role: 'status' }, icon('alert'), t('chat.newerFailed'), load) : load);
    }
  });

  /** The conversation was seen without any message: its first one is new. */
  let seenEmpty = false;
  // One place for what the history is up to: loading, failed, more, none.
  scope.effect(() => {
    const empty = !buffer.lines.value.some((l) => isMessage(l.kind));
    // (What happens to the page at the other end is said there.)
    const loading = buffer.loadingHistory.value && buffer.request?.kind !== 'after';
    const failed = buffer.historyFailed.value && buffer.request?.kind !== 'after';
    if (empty && !buffer.loadingHistory.value && (buffer.historyDone.value || !chat.client.has('draft/chathistory'))) seenEmpty = true;
    if (loading) {
      top.replaceChildren(loadingNote());
    } else if (failed) {
      top.replaceChildren(h('p', { class: 'loading-note', role: 'status' }, icon('alert'), t('chat.historyFailed'), h('button', { class: 'link', type: 'button', onclick: () => chat.loadOlder(buffer) }, t('chat.tryAgain'))));
    } else if (buffer.historyDone.value || buffer.kind === 'server' || !chat.client.has('draft/chathistory')) {
      top.replaceChildren(empty && buffer.kind !== 'server' ? emptyState(buffer) : h('p', { class: 'muted' }, t('chat.noMore')));
    } else {
      top.replaceChildren(older);
    }
  });

  // Infinite scroll: load older history when the top comes into view.
  if (typeof IntersectionObserver !== 'undefined') {
    const io = new IntersectionObserver((entries) => {
      if (list.childElementCount === 0 || buffer.historyFailed.peek()) return;
      // With both ends in view, loading one page after the other would go
      // on for ever: each drops what the other brought.
      if (buffer.newer.peek() && scroller.scrollHeight < 2 * scroller.clientHeight) return;
      const seen = (el: HTMLElement) => entries.some((e) => e.target === el && e.isIntersecting);
      if (seen(top)) chat.loadOlder(buffer);
      else if (seen(bottom)) chat.loadNewer(buffer);
    }, { root: scroller, rootMargin: '200px 0px 200px 0px' });
    io.observe(top);
    io.observe(bottom);
    // An observer only reports changes: look again after each page, in case
    // the top is still in view (a page of a few short messages).
    scope.effect(() => {
      if (buffer.loadingHistory.value) return;
      for (const el of [top, bottom]) {
        io.unobserve(el);
        io.observe(el);
      }
    });
    scope.onCleanup(() => io.disconnect());
  }

  // Each rendered row has its own scope for its effects (avatar, name), so
  // a row that is rendered again or leaves the buffer gives them up.
  const cache = new Map<Line, { el: HTMLElement; sig: string; scope: Scope }>();
  scope.onCleanup(() => {
    for (const entry of cache.values()) entry.scope.dispose();
    cache.clear();
  });
  const byMsgid = (msgid: string) => buffer.lines.peek().find((l) => l.msgid === msgid || l.call === msgid);
  // External previews a reader asked to load, by message (or row) and URL,
  // for the pane's lifetime: a row rebuilt for a reaction keeps them.
  const loadedExternal = new Set<string>();
  // Folded messages a reader unfolded.
  const unfolded = new Set<string>();
  // The message the open reaction picker reacts to.
  let pickerTarget: { msgid: string; close: () => void } | null = null;

  /** What `line` answers, as a way there. */
  const quoteOf = (replyTo: string, markdown: boolean, rowScope: Scope): HTMLElement => {
    const parent = byMsgid(replyTo);
    const look = { type: 'button', class: 'quote', title: t('chat.goToOriginal'), 'data-rove': true, tabindex: '-1' } as const;
    if (!parent) return h('button', look, icon('reply'), ' ', h('span', { class: 'quote-text' }, '…'));
    const name = h('strong', { class: `nick c${nickColour(parent.nick)}` });
    rowScope.text(name, () => chat.profiles.displayName(parent.nick));
    const text = parent.redacted ? t('chat.deleted') : parent.crypt && parent.crypt.state !== 'open' ? cryptText(parent.crypt) : parent.voice ? t('voice.message') : previewText(parent.text, markdown);
    return h('button', { ...look, onclick: () => goTo(parent.key) }, icon('reply'), name, ' ', h('span', { class: 'quote-text' }, text));
  };

  /** Who wrote `line`, and when. */
  const headOf = (line: Line, showProfile: () => void, rowScope: Scope): HTMLElement => {
    const name = h('button', { class: `nick c${nickColour(line.nick)}`, type: 'button', 'data-rove': true, tabindex: '-1', onclick: showProfile });
    const handle = h('span', { class: 'handle' });
    rowScope.effect(() => {
      const p = chat.profiles.get(line.nick);
      const display = p['display-name']?.trim();
      name.textContent = display || line.nick;
      if (p.color && /^#[0-9a-fA-F]{6}$/.test(p.color)) name.style.setProperty('--nick', p.color);
      else name.style.removeProperty('--nick');
      handle.textContent = display && display !== line.nick ? line.nick : '';
      handle.hidden = !handle.textContent;
    });
    return h(
      'div',
      { class: 'head' },
      name,
      handle,
      line.whisper ? h('span', { class: 'muted small' }, t('bots.whisper')) : null,
      line.account && !line.self ? h('span', { class: 'verified', title: t('profile.loggedInAs', { account: line.account }) }, icon('check')) : null,
      cryptMark(chat, buffer, line),
      h('time', { datetime: new Date(line.time).toISOString(), title: formatDateTime(line.time) }, formatTime(line.time)),
    );
  };

  /** Unfolds (or folds) the long message shown in `body`. */
  const foldToggle = (line: Line, body: HTMLElement): HTMLElement => {
    const toggle = h('button', { type: 'button', class: 'link fold', 'data-rove': true, tabindex: '-1' });
    const paint = () => {
      const open = unfolded.has(line.key);
      body.classList.toggle('folded', !open);
      toggle.setAttribute('aria-expanded', String(open));
      toggle.textContent = t(open ? 'chat.showLess' : 'chat.showMore');
    };
    toggle.addEventListener('click', () => {
      if (!unfolded.delete(line.key)) unfolded.add(line.key);
      paint();
    });
    paint();
    return toggle;
  };

  /** The files and players `line` links to; `body` is its rendered text. */
  const mediaOf = (line: Line, body: HTMLElement, markdown: boolean, rowScope: Scope): HTMLElement[] => {
    const consentKey = (url: string) => `${line.msgid ?? line.key}\0${url}`;
    const consent = {
      has: (url: string) => loadedExternal.has(consentKey(url)),
      add: (url: string) => { loadedExternal.add(consentKey(url)); },
    };
    // With Markdown the rendered links are the targets: formatting
    // markers around a URL are not part of it.
    return markdown
      ? previewsOf(Array.from(body.querySelectorAll('a[href]'), (a) => a.getAttribute('href') ?? ''), line.voice ?? null, rowScope, consent)
      : previews(line.text, line.voice ?? null, rowScope, consent);
  };

  /** The text of `line`, with what belongs to it. */
  const bodyOf = (line: Line, markdown: boolean, rowScope: Scope): HTMLElement[] => {
    const body = h('div', { class: 'body' });
    if (line.redacted) {
      body.append(h('em', { class: 'muted' }, t('chat.deleted')));
      return [body];
    }
    if (line.crypt && line.crypt.state !== 'open') {
      body.append(h('em', { class: `muted crypt-locked ${line.crypt.state}` }, icon(line.crypt.state === 'waiting' ? 'clock' : 'lock'), cryptText(line.crypt)));
      return [body];
    }
    if (line.kind === 'action') body.append(h('span', { class: 'muted' }, `* ${line.nick} `));
    body.append(...renderText(line.text, markdown));
    const parts: HTMLElement[] = [body];
    if (line.text.length > FOLD_CHARS || line.text.split('\n', FOLD_LINES + 1).length > FOLD_LINES) parts.push(foldToggle(line, body));
    const media = mediaOf(line, body, markdown, rowScope);
    if (media.length) parts.push(h('div', { class: 'media' }, ...media));
    // A voice message's URL is shown by its player.
    if (line.voice && media.some((m) => m.classList.contains('voice-player'))) body.hidden = true;
    return parts;
  };

  const reactionButton = (line: Line, emoji: string, who: readonly string[]): HTMLElement => {
    const mine = who.some((n) => chat.client.fold(n) === chat.client.fold(chat.client.nick.peek()));
    return h(
      'button',
      {
        type: 'button',
        class: `reaction${mine ? ' mine' : ''}`,
        title: who.join(', '),
        'aria-label': t('chat.reactedBy', { emoji, count: who.length, names: who.join(', ') }),
        'aria-pressed': String(mine),
        'data-rove': true,
        tabindex: '-1',
        onclick: () => line.msgid && chat.react(buffer, line.msgid, emoji),
      },
      h('span', { class: 'emoji' }, emoji),
      h('span', { class: 'count' }, String(who.length)),
    );
  };

  /** The button that opens the quick reactions, and those. */
  const reactTools = (line: Line, msgid: string): HTMLElement[] => {
    const palette = h('div', { class: 'palette', role: 'group', 'aria-label': t('chat.react'), hidden: true });
    const toggle = h('button', { type: 'button', class: 'react-toggle', title: t('chat.react'), 'aria-label': t('chat.react'), 'aria-expanded': 'false', onclick: () => {
      palette.hidden = !palette.hidden;
      toggle.setAttribute('aria-expanded', String(!palette.hidden));
    } }, icon('smile'));
    // Done reacting: close the palette and leave focus on a control that
    // is still visible.
    const done = () => {
      palette.hidden = true;
      toggle.setAttribute('aria-expanded', 'false');
      focusReactToggle(line.key);
    };
    for (const emoji of QUICK_REACTIONS) {
      palette.append(h('button', { type: 'button', onclick: () => { chat.react(buffer, msgid, emoji); done(); } }, emoji));
    }
    const more = h('button', { type: 'button', title: t('chat.moreReactions'), 'aria-label': t('chat.moreReactions'), 'aria-haspopup': 'dialog', 'aria-expanded': 'false' }, icon('plus'));
    more.addEventListener('click', () => {
      if (more.getAttribute('aria-expanded') === 'true') closeEmojiPicker();
      else {
        const close = openEmojiPicker(more, (emoji, keepOpen) => {
          chat.react(buffer, msgid, emoji);
          // Shift picks several: the palette (and the picker's anchor)
          // stays until the last one.
          if (!keepOpen) done();
        }, scope, () => focusReactToggle(line.key));
        // Bound to the message, not to this row (a reaction echo
        // rebuilds the row): it closes once the message is gone.
        pickerTarget = { msgid, close };
      }
    });
    palette.append(more);
    return [toggle, palette];
  };

  /** What can be done with `line`. */
  const actionsOf = (line: Line, msgid: string, moderating: boolean): HTMLElement => {
    const actions = h('div', { class: 'actions', role: 'toolbar', 'aria-label': t('chat.actions') });
    actions.append(
      h('button', { type: 'button', title: t('chat.reply'), 'aria-label': t('chat.reply'), onclick: () => (replyTo.value = line) }, icon('reply')),
    );
    if (chat.client.has('message-tags')) actions.append(...reactTools(line, msgid));
    if ((line.self || moderating) && chat.client.has('draft/message-redaction')) {
      const question = line.self ? t('chat.deleteConfirm') : t('chat.deleteOther', { nick: chat.profiles.displayName(line.nick) });
      actions.append(h('button', { type: 'button', title: t('chat.delete'), 'aria-label': t('chat.delete'), onclick: () => { if (confirm(question)) chat.redact(buffer, msgid); } }, icon('trash')));
    }
    return actions;
  };

  const renderLine = (line: Line, continuation: boolean, { markdown, moderating }: Look, rowScope: Scope): HTMLElement => {
    if (!isMessage(line.kind)) {
      return h('li', { class: `line event ${line.kind}` }, h('time', { datetime: new Date(line.time).toISOString() }, formatTime(line.time)), h('span', { class: 'text' }, eventText(line)));
    }
    const flags = { cont: continuation, self: line.self, highlight: line.highlight, voice: !!line.voice };
    const classes = ['line', line.kind, ...Object.entries(flags).filter(([, on]) => on).map(([name]) => name)].join(' ');
    const li = h('li', { class: classes, 'data-key': line.key, tabindex: '-1' });
    const gutter = h('div', { class: 'gutter' });
    const content = h('div', { class: 'content' });
    li.append(gutter, content);
    if (line.replyTo) content.append(quoteOf(line.replyTo, markdown, rowScope));
    if (!continuation || line.replyTo) {
      const showProfile = () => openProfileCard(chat, line.nick, { message: () => chat.openQuery(line.nick), channel: buffer, ...(line.account ? { account: line.account } : {}) });
      gutter.append(h('button', { type: 'button', class: 'avatar-button', tabindex: '-1', 'aria-hidden': 'true', onclick: showProfile }, avatar(rowScope, chat, line.nick, 'md')));
      content.append(headOf(line, showProfile, rowScope));
    } else {
      gutter.append(h('time', { class: 'hover-time', datetime: new Date(line.time).toISOString(), title: formatDateTime(line.time) }, formatTime(line.time)));
    }
    content.append(...bodyOf(line, markdown, rowScope));
    // (What the server says does not belong to an encrypted message.)
    if (line.preview && !line.redacted && !line.crypt) content.append(previewCard(line.preview, line.text, rowScope));
    if (line.msgid || line.call || line.work) content.append(stepsOf(rowScope, chat, buffer, line));
    const reactions = Object.entries(line.reactions);
    if (reactions.length) content.append(h('div', { class: 'reactions' }, ...reactions.map(([emoji, who]) => reactionButton(line, emoji, who))));
    if (line.msgid && !line.redacted && buffer.kind !== 'server') li.append(actionsOf(line, line.msgid, moderating));
    return li;
  };

  /** Focus the react button of the row now showing the line `key` (an echo
   * may have replaced the row the picker was opened from), showing its
   * toolbar while it has focus. */
  function focusReactToggle(key: string): void {
    const row = [...list.children].find((el): el is HTMLElement => el instanceof HTMLElement && el.dataset.key === key);
    const target = row?.querySelector<HTMLElement>('.actions .react-toggle');
    if (!row || !target) return;
    row.classList.add('show-actions');
    target.focus();
    row.addEventListener('focusout', (e) => {
      if (!row.contains(e.relatedTarget as Node | null)) row.classList.remove('show-actions');
    });
  }

  const atBottom = () => scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 40;
  // Whether the view follows the newest message. Kept from the user's own
  // scrolling, not measured at render time: a pane that is rendered before
  // it is in the layout, or rows that grow after rendering (fonts,
  // previews, voice players), would otherwise leave it stranded mid-way.
  let pinned = true;
  let lastTop = 0;
  // Where the view last was at the bottom or moved down: upward movement
  // counts from there, so many small steps (a slow drag) add up.
  let anchorTop = 0;
  let lastKey: string | undefined;
  /** Newer lines were not loaded when the list was last drawn. */
  let wasDetached = false;
  // Instant: a smooth scroll would pass through positions that read as
  // the user scrolling up.
  const setTop = (top: number) => {
    if (typeof scroller.scrollTo === 'function') scroller.scrollTo({ top, behavior: 'instant' });
    else scroller.scrollTop = top;
  };
  const toBottom = () => setTop(scroller.scrollHeight);

  const rowOf = (key: string) => list.querySelector<HTMLElement>(`[data-key="${CSS.escape(key)}"]`);
  /** Show the message `key` in the middle of the view, and point at it. */
  function goTo(key: string): boolean {
    const row = rowOf(key);
    if (!row) return false;
    pinned = false;
    row.scrollIntoView({ block: 'center' });
    row.classList.add('flash');
    setTimeout(() => row.classList.remove('flash'), 1600);
    setCurrent(row);
    row.focus({ preventScroll: true });
    return true;
  }

  // One stop for the Tab key: the arrow keys move between messages, and Tab
  // goes on to what the current one offers (links, reactions, actions).
  let current: HTMLElement | null = null;
  function setCurrent(row: HTMLElement | null): void {
    if (current === row) return;
    for (const [el, index] of [[current, '-1'], [row, '0']] as const) {
      if (!el) continue;
      el.setAttribute('tabindex', index);
      for (const inner of el.querySelectorAll('[data-rove]')) inner.setAttribute('tabindex', index);
    }
    current = row;
    // Without a message to stop at, the view itself can be scrolled by key.
    scroller.setAttribute('tabindex', row ? '-1' : '0');
  }
  list.addEventListener('focusin', (e) => {
    const row = (e.target as Element).closest<HTMLElement>('li[data-key]');
    if (row) setCurrent(row);
  });
  list.addEventListener('keydown', (e) => {
    if (e.target !== current || !current || e.altKey || e.ctrlKey || e.metaKey) return;
    const rows = [...list.querySelectorAll<HTMLElement>('li[data-key]')];
    const at = rows.indexOf(current);
    const next = e.key === 'ArrowUp' ? rows[at - 1] : e.key === 'ArrowDown' ? rows[at + 1] : e.key === 'Home' ? rows[0] : e.key === 'End' ? rows.at(-1) : undefined;
    if (!['ArrowUp', 'ArrowDown', 'Home', 'End'].includes(e.key)) return;
    e.preventDefault();
    if (next) {
      next.focus({ preventScroll: true });
      next.scrollIntoView({ block: 'nearest' });
    } else if (e.key === 'ArrowUp') chat.loadOlder(buffer);
  });

  // Messages that arrived below the view while it was scrolled up, and the
  // way there; the first unread message, and the way back to it.
  const below = signal(0);
  const latest = h('button', { type: 'button', class: 'jump jump-latest', onclick: () => {
    pinned = true;
    // (When that is not loaded, the view follows once it is.)
    if (buffer.newer.peek()) chat.toLatest(buffer);
    else toBottom();
    away.value = false;
    below.value = 0;
    chat.markRead(buffer);
    // The button goes: the focus stays in the conversation.
    scroller.focus({ preventScroll: true });
  } });
  const away = signal(false);
  scope.effect(() => {
    const waiting = buffer.newer.value;
    const count = below.value + (waiting?.filter((l) => isMessage(l.kind)).length ?? 0);
    latest.hidden = !away.value && !waiting;
    latest.replaceChildren(icon('arrowDown'), count ? t(count === 1 ? 'chat.oneBelow' : 'chat.newBelow', { count }) : t('chat.toLatest'));
  });
  const firstUnread = h('button', { type: 'button', class: 'jump jump-unread', hidden: true, onclick: () => {
    const row = separators.get('unread')?.nextElementSibling;
    firstUnread.hidden = true;
    if (row instanceof HTMLElement && row.dataset.key) goTo(row.dataset.key);
  } }, icon('arrowUp'), t('chat.toUnread'));
  /** Offer the way to the first unread message while it is above the view. */
  const checkUnread = () => {
    const mark = separators.get('unread');
    firstUnread.hidden = !mark?.isConnected || scroller.clientHeight === 0 || mark.getBoundingClientRect().bottom >= scroller.getBoundingClientRect().top;
  };

  // Day and unread separators, kept like the rows.
  const separators = new Map<string, HTMLElement>();
  const separator = (key: string, cls: string, text: string): HTMLElement => {
    let el = separators.get(key);
    if (!el) {
      el = h('li', { class: cls }, h('span', {}, text));
      separators.set(key, el);
    }
    return el;
  };
  // Up to where the conversation was read when it was opened: the line
  // stays where it is while one reads on.
  let marker = 0;
  let unreadBefore = 0;
  let restored = positions.get(buffer);
  positions.delete(buffer);
  scope.onCleanup(() => {
    buffer.reading = false;
    if (pinned || scroller.clientHeight === 0) return;
    const top = scroller.getBoundingClientRect().top;
    const row = [...list.querySelectorAll<HTMLElement>('li[data-key]')].find((el) => el.getBoundingClientRect().bottom > top);
    if (row?.dataset.key) positions.set(buffer, { key: row.dataset.key, offset: top - row.getBoundingClientRect().top });
  });

  let newest: Line | undefined;
  /** Read new messages out: who said what, or only how many. */
  const announce = (lines: readonly Line[], moved: boolean) => {
    const last = lines.at(-1);
    const before = newest;
    newest = last;
    if (moved || !last || last.key === before?.key || buffer.loadingHistory.peek() || (!before && !seenEmpty)) return;
    const from = lines.findLastIndex((l) => l.key === before?.key);
    const fresh = lines.slice(from + 1).filter((l) => isMessage(l.kind) && !l.self && l.time >= (before?.time ?? 0));
    if (!fresh.length) return;
    announcer.textContent =
      fresh.length > ANNOUNCE_MAX
        ? t('chat.newBelow', { count: fresh.length })
        : fresh.map((l) => `${chat.profiles.displayName(l.nick)}: ${l.voice ? t('voice.message') : previewText(l.text, ctx.markdown(), 200)}`).join('. ');
  };

  /** Close the reaction picker when its message was redacted or left the
   * buffer: a pick would react to something no longer shown. */
  const checkPicker = (lines: readonly Line[]) => {
    if (!pickerTarget) return;
    const { msgid, close } = pickerTarget;
    const target = lines.find((l) => l.msgid === msgid);
    if (target && !target.redacted) return;
    pickerTarget = null;
    close();
  };

  /** The line between read and unread moves once something new is unread. */
  const moveMarker = () => {
    const unread = buffer.unread.peek();
    if (!marker || (unread > 0 && !unreadBefore)) marker = buffer.readMarker.peek();
    unreadBefore = unread;
  };

  /** How many messages came after the newest one of last time. */
  const arrivedIn = (lines: readonly Line[]): number => {
    if (!lines.length || lastKey === undefined || lines.at(-1)?.key === lastKey) return 0;
    return lines.slice(lines.findLastIndex((l) => l.key === lastKey) + 1).filter((l) => isMessage(l.kind)).length;
  };

  /** The row of `line`: the one there is, unless it would look different. */
  const rowFor = (line: Line, continuation: boolean, look: Look): HTMLElement => {
    // (What it answers may be decrypted only later.)
    const quoted = line.replyTo ? byMsgid(line.replyTo)?.crypt?.state : '';
    const sig = `${continuation}|${look.markdown}|${look.external}|${look.moderating}|${look.encrypted}|${quoted}`;
    const cached = cache.get(line);
    if (cached?.sig === sig) return cached.el;
    cached?.scope.dispose();
    const rowScope = new Scope();
    const el = renderLine(line, continuation, look, rowScope);
    cache.set(line, { el, sig, scope: rowScope });
    return el;
  };

  /** The rows of `lines`, with the separators between them. */
  const rowsFor = (lines: readonly Line[], showEvents: boolean, look: Look): HTMLElement[] => {
    const nodes: HTMLElement[] = [];
    let prev: Line | undefined;
    let markerShown = false;
    for (const line of lines) {
      if (!showEvents && ['join', 'part', 'quit', 'nick'].includes(line.kind)) continue;
      const today = dayOf(line.time);
      if (!prev || dayOf(prev.time) !== today) nodes.push(separator(`day ${today}`, 'day', formatDay(line.time)));
      if (!markerShown && prev && startsUnread(prev, line, marker)) {
        nodes.push(separator('unread', 'unread-marker', t('chat.newMessages')));
        markerShown = true;
      }
      nodes.push(rowFor(line, continues(prev, line), look));
      prev = line;
    }
    return nodes;
  };

  /** Give up the rows of lines that left the buffer (replaced by an echo,
   * trimmed). */
  const dropRows = (lines: readonly Line[]) => {
    const present = new Set(lines);
    for (const [line, entry] of cache) {
      if (present.has(line)) continue;
      entry.scope.dispose();
      cache.delete(line);
    }
  };

  /** The first message in view that `lines` still contains, and where it is. */
  const anchorRow = (lines: readonly Line[]): { key: string; top: number } | null => {
    const from = scroller.getBoundingClientRect().top;
    const keys = new Set(lines.map((l) => l.key));
    for (const el of list.children) {
      if (!(el instanceof HTMLElement) || !el.dataset.key || !keys.has(el.dataset.key)) continue;
      const at = el.getBoundingClientRect();
      if (at.height > 0 && at.bottom > from) return { key: el.dataset.key, top: at.top };
    }
    return null;
  };

  const newestRow = (): HTMLElement | null =>
    list.querySelector<HTMLElement>('li[data-key]:last-of-type') ?? [...list.querySelectorAll<HTMLElement>('li[data-key]')].at(-1) ?? null;

  /** The line whose react button `el` is, if it is one. */
  const reactToggleKey = (el: Element): string | undefined =>
    el.classList.contains('react-toggle') && list.contains(el) ? el.closest<HTMLElement>('li[data-key]')?.dataset.key : undefined;

  /** Show `nodes`, keeping the current row and the focus where they are. */
  const placeRows = (nodes: readonly HTMLElement[]) => {
    // A focused react button whose row is replaced (its reaction's echo
    // arrives) keeps the focus on the new row, unless the user moved on.
    const focused = document.activeElement;
    const focusedKey = focused && reactToggleKey(focused);
    const rowFocused = focused !== null && focused === current;
    place(list, nodes);
    // A rebuilt row stays the current one; without one it is the newest.
    const key = current?.dataset.key;
    if (!current?.isConnected || !key) {
      const row = (key ? rowOf(key) : null) ?? newestRow();
      setCurrent(row);
      if (rowFocused && document.activeElement !== focused) row?.focus({ preventScroll: true });
    }
    // The focus is lost when the old row left the list (focus fell back
    // to the body); a focus still on the same node needs no restore.
    if (focusedKey && document.activeElement !== focused) focusReactToggle(focusedKey);
  };

  /** Back to where the conversation was left, once that is there; whether
   * it is. */
  const restore = (): boolean => {
    if (!restored || !rowOf(restored.key)) return false;
    const { key, offset } = restored;
    restored = undefined;
    pinned = false;
    away.value = true;
    requestAnimationFrame(() => {
      const row = rowOf(key);
      if (row && !pinned) setTop(scroller.scrollTop + row.getBoundingClientRect().top - scroller.getBoundingClientRect().top + offset);
    });
    return true;
  };

  /** What is new in `lines` since the last time. Sending a message brings the
   * view back to the newest one. Compared by key: a reaction or edit replaces
   * the line object, not the message. (While the window moves through the
   * history, its last line is not something new.) */
  const newsIn = (lines: readonly Line[]) => {
    const last = lines.at(-1);
    const detached = buffer.newer.peek() !== null;
    const moved = detached || wasDetached;
    wasDetached = detached;
    const ownNew = !moved && !!last?.self && last.key !== lastKey;
    const arrived = moved ? 0 : arrivedIn(lines);
    lastKey = last?.key;
    return { detached, moved, ownNew, arrived };
  };

  /** Call the result once the rows have changed: what is being read stays in
   * place. */
  const keepPlace = (lines: readonly Line[]): (() => void) => {
    const firstKey = () => list.querySelector<HTMLElement>('li[data-key]')?.dataset.key;
    const firstBefore = firstKey();
    const { scrollHeight, scrollTop } = scroller;
    const anchor = anchorRow(lines);
    return () => {
      const kept = anchor && rowOf(anchor.key);
      if (kept) {
        // Lines came or went above.
        const by = kept.getBoundingClientRect().top - anchor.top;
        if (by) setTop(scroller.scrollTop + by);
      } else if (firstBefore && firstKey() !== firstBefore) {
        setTop(scrollTop + (scroller.scrollHeight - scrollHeight));
      }
    };
  };

  scope.effect(() => {
    const lines = buffer.lines.value;
    checkPicker(lines);
    const showEvents = ctx.showEvents();
    const markdown = ctx.markdown();
    // Rows are rebuilt when the external-media setting changes, so a switch
    // turned off stops previews that have not been fetched yet.
    const look: Look = { markdown, external: externalMedia.value, moderating: chat.operates(buffer), encrypted: chat.encryption.encrypts(buffer) };
    moveMarker();
    const { detached, moved, ownNew, arrived } = newsIn(lines);
    if (detached) pinned = false;
    const jumped = buffer.toEnd && !detached;
    if (jumped) buffer.toEnd = false;
    const stick = pinned || ownNew || jumped || list.childElementCount === 0;
    const stay = stick ? toBottom : keepPlace(lines);

    const nodes = rowsFor(lines, showEvents, look);
    dropRows(lines);
    placeRows(nodes);
    announce(lines, moved);
    // Where it was left, not at the newest message.
    if (!restore()) {
      if (stick) pinned = !detached;
      stay();
    }
    if (!pinned && arrived && !ownNew) below.value += arrived;
    requestAnimationFrame(checkUnread);
  });

  // A search result or a reply asked for elsewhere.
  scope.effect(() => {
    const msgid = buffer.jump.value;
    if (!msgid) return;
    const line = byMsgid(msgid);
    buffer.jump.value = null;
    // Once the pane (built for this) is in the page.
    if (line) requestAnimationFrame(() => goTo(line.key));
  });

  // Our messages on their way, and those that did not make it.
  const outgoing = h('ol', { class: 'lines outgoing-list', 'aria-label': t('chat.sending') });
  scope.effect(() => {
    const waiting = buffer.outgoing.value;
    outgoing.hidden = !waiting.length;
    outgoing.replaceChildren(...waiting.map(outgoingRow));
    if (waiting.length && pinned) toBottom();
  });
  scroller.append(outgoing);

  function outgoingRow(message: Outgoing): HTMLElement {
    const failed = message.state === 'failed';
    return h(
      'li',
      { class: `line outgoing ${message.state}` },
      h('div', { class: 'gutter' }, failed ? icon('alert') : h('span', { class: 'spinner', 'aria-hidden': 'true' })),
      h(
        'div',
        { class: 'content' },
        h('div', { class: 'body' }, ...renderText(message.action ? message.text.slice(4) : message.text, ctx.markdown())),
        failed
          ? h(
              'p',
              { class: 'outgoing-note', role: 'alert' },
              h('span', {}, message.reason),
              h('button', { type: 'button', class: 'link', onclick: () => chat.retry(buffer, message.id) }, t('chat.tryAgain')),
              h('button', { type: 'button', class: 'link', onclick: () => {
                chat.discard(buffer, message.id);
                giveBack(buffer, message.text);
              } }, t('chat.editUnsent')),
              h('button', { type: 'button', class: 'link danger', onclick: () => chat.discard(buffer, message.id) }, t('chat.discard')),
            )
          : h('span', { class: 'sr-only' }, t('chat.sending')),
      ),
    );
  }

  // Rows that change size, and the pane entering the layout, keep a pinned
  // view at the bottom.
  if (typeof ResizeObserver !== 'undefined') {
    const ro = new ResizeObserver(() => {
      if (pinned) toBottom();
    });
    ro.observe(scroller);
    ro.observe(list);
    scope.onCleanup(() => ro.disconnect());
  }

  scroller.addEventListener('scroll', () => {
    // A hidden or detached pane reports no size: that is no scrolling.
    if (scroller.clientHeight === 0) return;
    // Only scrolling up lets go of the bottom; content added above (older
    // history) moves the position down and keeps the choice.
    const top = scroller.scrollTop;
    if (atBottom()) {
      // (The end of what is loaded need not be the newest message.)
      pinned = !buffer.newer.peek();
      anchorTop = top;
    } else if (top >= lastTop) {
      anchorTop = top;
    } else if (top < anchorTop - 1) {
      pinned = false;
    }
    lastTop = top;
    away.value = !pinned && !atBottom();
    buffer.reading = !pinned && chat.client.has('draft/chathistory');
    if (atBottom()) below.value = 0;
    checkUnread();
    if (atBottom() && buffer.unread.peek() > 0) chat.markRead(buffer);
  });

  // Typing indicator.
  const typing = h('div', { class: 'typing', 'aria-live': 'polite' });
  scope.text(typing, () => {
    const who = buffer.typing.value;
    if (who.length === 0) return '';
    if (who.length === 1) return t('chat.typingOne', { a: who[0] ?? '' });
    if (who.length === 2) return t('chat.typingTwo', { a: who[0] ?? '', b: who[1] ?? '' });
    return t('chat.typingMany');
  });

  const view = h('div', { class: 'view' }, firstUnread, scroller, latest);
  const pane = h('section', { class: 'pane', 'aria-label': buffer.kind === 'server' ? t('nav.server') : buffer.name.peek() }, view, announcer, typing);
  if (buffer.kind !== 'server') pane.append(encryptionNote(scope, chat, buffer), composer(scope, ctx, buffer, replyTo, pane));
  return pane;
}

/** A conversation without messages: what it is, and what to do. */
function emptyState(buffer: Buffer): HTMLElement {
  const name = buffer.name.peek();
  return h('div', { class: 'empty-state' }, icon(buffer.kind === 'channel' ? 'hash' : 'at'), h('h2', {}, name), h('p', { class: 'muted' }, t(buffer.kind === 'channel' ? 'chat.emptyChannel' : 'chat.emptyQuery', { name })));
}

/** `text` back into the composer of `buffer` (after what is there). */
function giveBack(buffer: Buffer, text: string): void {
  composers.get(buffer)?.add(text);
}

function composer(scope: Scope, ctx: MessageContext, buffer: Buffer, replyTo: ReturnType<typeof signal<Line | null>>, pane: HTMLElement): HTMLElement {
  const { chat } = ctx;
  const input = h('textarea', { rows: 1, enterkeyhint: 'send', 'aria-label': t('chat.placeholder', { target: buffer.name.peek() }) });
  scope.attr(input, 'placeholder', () => t(chat.encryption.encrypts(buffer) ? 'crypt.placeholder' : 'chat.placeholder', { target: buffer.name.value }));
  const draftKey = () => chat.key(buffer.name.peek());
  input.value = drafts.get(buffer) ?? savedDraft(draftKey());
  // This composer holds it from now on.
  drafts.delete(buffer);
  let closed = false;
  // A message that did not go out (the connection closed while it waited):
  // its text back into this buffer's composer, unless something new is there.
  const fill = (text: string) => {
    input.value = text;
    form.classList.add('has-text');
    saveDraft(draftKey(), text);
    resize();
  };
  const own = {
    restore: (text: string) => {
      if (input.value) return false;
      fill(text);
      return true;
    },
    add: (text: string) => {
      fill(input.value ? `${input.value}\n${text}` : text);
      input.focus();
    },
  };
  composers.set(buffer, own);
  scope.onCleanup(() => {
    closed = true;
    clearTimeout(saving);
    saveDraft(draftKey(), input.value);
    if (composers.get(buffer) === own) composers.delete(buffer);
    if (input.value) drafts.set(buffer, input.value);
    else drafts.delete(buffer);
  });
  // Kept across a reload, too; written once the typing pauses.
  let saving: ReturnType<typeof setTimeout> | undefined;

  const resize = () => {
    input.style.height = 'auto';
    input.style.height = `${Math.min(input.scrollHeight, 160)}px`;
  };
  // To the composer open for the buffer now (this one, or one opened
  // since), else as its draft.
  const unsent = (text: string) => () => {
    const open = composers.get(buffer);
    chat.toast(t('chat.notSent'), 'error');
    if (open) return open.restore(text);
    // Something new is in the way: it stays with the unsent messages.
    if (drafts.get(buffer)) return false;
    drafts.set(buffer, text);
    saveDraft(draftKey(), text);
    return true;
  };
  const send = () => {
    const text = input.value.replace(/\s+$/, '');
    if (!text.trim()) return;
    const reply = replyTo.peek();
    const parent = reply?.msgid;
    // Cleared first: a command may switch buffers (`/query`, `/msg`), and
    // the composer saves what it still holds as this buffer's draft.
    input.value = '';
    clearTimeout(saving);
    saveDraft(draftKey(), '');
    replyTo.value = null;
    form.classList.remove('has-text');
    resize();
    try {
      if (text.startsWith('/') && !text.startsWith('/me ') && !text.startsWith('//')) {
        command(chat, buffer, text.slice(1), ctx);
      } else {
        chat.say(buffer, text.startsWith('//') ? text.slice(1) : text, parent, {}, unsent(text));
      }
    } catch (err) {
      // Not sent (a line break in a command, say): give the text back, as
      // this buffer's draft if the command switched away from it already.
      if (closed) drafts.set(buffer, text);
      fill(text);
      replyTo.value = reply;
      chat.toast(err instanceof Error ? err.message : String(err), 'error');
    }
  };
  const completion = attachCompletion(scope, chat, buffer, input);
  input.addEventListener('keydown', (e) => {
    if (completion.key(e)) return;
    if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      send();
    } else if (e.key === 'Escape') {
      replyTo.value = null;
    }
  });
  input.addEventListener('input', () => {
    form.classList.toggle('has-text', input.value.trim().length > 0);
    resize();
    chat.typing(buffer, input.value);
    clearTimeout(saving);
    saving = setTimeout(() => saveDraft(draftKey(), input.value), 400);
  });

  const doUpload = (file: Blob, name: string, tags: Record<string, string> = {}) => {
    if (!ctx.uploadTarget()) return;
    const parent = replyTo.peek()?.msgid;
    replyTo.value = null;
    startUpload(buffer, ctx.uploadTarget, file, name, (url) => {
      chat.say(buffer, url, parent, tags, () => {
        chat.toast(t('chat.notSent'), 'error');
        return false;
      });
    });
  };

  const fileInput = h('input', { type: 'file', hidden: true, multiple: true, 'aria-label': t('chat.upload'), tabindex: '-1' });
  fileInput.addEventListener('change', () => {
    for (const file of fileInput.files ?? []) doUpload(file, file.name);
    fileInput.value = '';
  });
  input.addEventListener('paste', (e) => {
    const files = [...(e.clipboardData?.files ?? [])];
    if (files.length && ctx.canUpload()) {
      e.preventDefault();
      for (const file of files) doUpload(file, file.name || 'pasted.png');
    }
  });

  const attach = h('button', { type: 'button', class: 'icon-button', title: t('chat.upload'), 'aria-label': t('chat.upload'), onclick: () => fileInput.click() }, icon('clip'));
  // Voice messages: the recording bar replaces the composer row while
  // it runs (Escape cancels, Enter sends).
  let activeRecording: { cancel: () => void } | null = null;
  // Set while the microphone permission prompt is open, so a second click
  // cannot start a second (leaked, still-live) recording.
  let starting = false;
  let disposed = false;
  const mic = h('button', { type: 'button', class: 'icon-button', title: t('chat.record'), 'aria-label': t('chat.record') }, icon('mic'));
  mic.addEventListener('click', async () => {
    if (starting || activeRecording) return;
    starting = true;
    try {
      const started = await startRecording({
        send: (recording) => doUpload(recording.blob, recording.name, { [VOICE_TAG]: encodeVoice(recording.meta) }),
        done: () => {
          activeRecording = null;
          bar?.remove();
          row.hidden = false;
          input.focus();
        },
        error: (message) => chat.toast(message, 'error'),
      });
      if (!started) return;
      if (disposed) {
        started.cancel();
        return;
      }
      activeRecording = started;
      bar = started.el;
      row.hidden = true;
      row.after(bar);
      // The bar's send button takes the focus (the mic button just hid):
      // Enter sends, Escape discards.
      bar.querySelector<HTMLButtonElement>('button.primary')?.focus();
    } finally {
      starting = false;
    }
  });
  let bar: HTMLElement | null = null;
  scope.onCleanup(() => {
    disposed = true;
    activeRecording?.cancel();
  });
  scope.effect(() => {
    const allowed = ctx.canUpload();
    attach.hidden = !allowed;
    mic.hidden = !allowed || voiceMime() === null;
  });

  const emojiButton = h('button', { type: 'button', class: 'icon-button emoji-button', title: t('chat.emoji'), 'aria-label': t('chat.emoji'), 'aria-haspopup': 'dialog', 'aria-expanded': 'false' }, icon('smile'));
  emojiButton.addEventListener('click', () => {
    if (emojiButton.getAttribute('aria-expanded') === 'true') {
      closeEmojiPicker();
      input.focus();
      return;
    }
    // Remember the caret: the picker's search field takes the focus.
    noteCaret();
    openEmojiPicker(emojiButton, (emoji, keepOpen) => {
      // Offsets taken from another draft (keyboard focus can return to it
      // with the picker still open, and edit it) mean nothing.
      if (input.value === caret.draft) input.setSelectionRange(caret.start, caret.end);
      insertAtCaret(input, emoji);
      // Shift+click keeps the picker open: the next emoji goes after this one.
      noteCaret();
      if (!keepOpen) input.focus();
    }, scope);
  });
  // The caret the operator chose last, with the draft it belongs to: kept
  // up to date while the picker is open, so moving the caret (without
  // editing) before picking an emoji puts the emoji there.
  let caret = { start: 0, end: 0, draft: '' };
  function noteCaret(): void {
    const start = input.selectionStart ?? input.value.length;
    caret = { start, end: input.selectionEnd ?? start, draft: input.value };
  }
  for (const type of ['select', 'keyup', 'mouseup', 'input'] as const) input.addEventListener(type, noteCaret);
  const onSelectionChange = () => {
    if (document.activeElement === input) noteCaret();
  };
  document.addEventListener('selectionchange', onSelectionChange);
  scope.onCleanup(() => document.removeEventListener('selectionchange', onSelectionChange));

  const sendButton = h('button', { type: 'button', class: 'icon-button primary', title: t('chat.send'), 'aria-label': t('chat.send'), onclick: send }, icon('send'));

  const replyBanner = h('div', { class: 'reply-banner' });
  scope.effect(() => {
    const line = replyTo.value;
    replyBanner.hidden = !line;
    replyBanner.replaceChildren();
    if (line) {
      replyBanner.append(
        h('span', {}, t('chat.replyingTo', { nick: line.nick }), ': ', h('span', { class: 'muted' }, line.voice ? t('voice.message') : previewText(line.text, ctx.markdown(), 80))),
        h('button', { type: 'button', class: 'icon-button', 'aria-label': t('chat.cancel'), onclick: () => (replyTo.value = null) }, icon('close')),
      );
      input.focus();
    }
  });

  const row = h('div', { class: 'composer-row' }, attach, input, emojiButton, mic, sendButton);
  const form = h('div', { class: 'composer' }, completion.popup, completion.status, replyBanner, uploadList(scope, buffer, ctx.uploadTarget), row, fileInput);
  form.classList.toggle('has-text', input.value.trim().length > 0);
  // A restored draft of several lines: sized once the composer is laid out.
  if (input.value) requestAnimationFrame(resize);
  // Files dropped anywhere on the conversation.
  const dropHint = h('div', { class: 'drop-hint', hidden: true, 'aria-hidden': 'true' }, icon('upload'), t('chat.dropFiles'));
  pane.append(dropHint);
  let over = 0;
  const hasFiles = (e: DragEvent) => ctx.canUpload() && [...(e.dataTransfer?.types ?? [])].includes('Files');
  pane.addEventListener('dragenter', (e) => {
    if (hasFiles(e)) dropHint.hidden = ++over <= 0;
  });
  pane.addEventListener('dragleave', (e) => {
    if (hasFiles(e)) dropHint.hidden = (over = Math.max(0, over - 1)) === 0;
  });
  pane.addEventListener('dragover', (e) => {
    if (hasFiles(e)) e.preventDefault();
  });
  pane.addEventListener('drop', (e) => {
    over = 0;
    dropHint.hidden = true;
    if (!hasFiles(e)) return;
    e.preventDefault();
    for (const file of e.dataTransfer?.files ?? []) doUpload(file, file.name);
  });
  return form;
}

/** Slash commands typed into the composer. */
/** A command without what it needs. */
const needs = (verb: string): Error => new Error(t('chat.commandNeeds', { command: verb, args: COMMANDS.find((c) => c.name === verb)?.args ?? '' }));

/** Hide or show again what `nick` writes, and say so. */
export function ignorePerson(chat: Chat, nick: string, known: string | undefined, hide: boolean): void {
  const account = known ?? chat.accountOf(nick);
  chat.ignore(nick, account, hide);
  chat.toast(t(hide ? 'ignore.done' : 'ignore.undone', { nick }), 'info', hide ? { label: t('ignore.undo'), run: () => ignorePerson(chat, nick, account, false) } : undefined);
}

/** How long `/ban` and `/mute` are for. A word that is no time is a mistake:
 * without it, the ban would be there for good. */
function lengthFrom(verb: string, word: string | undefined): number | undefined {
  const minutes = word ? minutesOf(word) : undefined;
  if (word && !minutes) throw needs(verb);
  return minutes;
}

/** What an operator does to people: each command takes at least a nick. */
const MODERATION: Record<string, (chat: Chat, channel: Buffer, who: string[]) => void> = {
  kick: (chat, channel, [nick = '', ...reason]) => kick(chat, channel, nick, reason.join(' ')),
  ban: (chat, channel, [who = '', length]) => void ban(chat, channel, who, { minutes: lengthFrom('ban', length) }),
  unban: (chat, channel, [who = '']) => void unban(chat, channel, who),
  mute: (chat, channel, [who = '', length]) => void ban(chat, channel, who, { mute: true, minutes: lengthFrom('mute', length) }),
  unmute: (chat, channel, [who = '']) => void unban(chat, channel, who, true),
  op: (chat, channel, nicks) => setStatus(chat, channel, nicks, 'o', true),
  deop: (chat, channel, nicks) => setStatus(chat, channel, nicks, 'o', false),
  voice: (chat, channel, nicks) => setStatus(chat, channel, nicks, 'v', true),
  devoice: (chat, channel, nicks) => setStatus(chat, channel, nicks, 'v', false),
};

/** The commands about a channel: false when `verb` is none of them. */
function channelCommand(chat: Chat, buffer: Buffer, verb: string, rest: string[]): boolean {
  const args = rest.filter(Boolean);
  // `/mode` and `/invite` may name another channel, `/mode` also oneself.
  const at = verb === 'mode' ? 0 : verb === 'invite' ? 1 : -1;
  const { client } = chat;
  const other = (name: string) => client.isChannel(name) || (verb === 'mode' && client.fold(name) === client.fold(client.nick.peek()));
  const named = args[at] && other(args[at]) ? args.splice(at, 1)[0] : undefined;
  const act = Object.hasOwn(MODERATION, verb) ? MODERATION[verb] : undefined;
  if (!act && at === -1) return false;
  if (!named && buffer.kind !== 'channel') throw new Error(t('chat.channelOnly', { command: verb }));
  if (!args.length && verb !== 'mode') throw needs(verb);
  const channel = named ?? buffer.name.peek();
  if (act) act(chat, buffer, args);
  else if (verb === 'mode') chat.client.send('MODE', [channel, ...args]);
  else {
    const [nick = ''] = args;
    chat.client.send('INVITE', [nick, channel]);
  }
  return true;
}

type CommandContext = Pick<MessageContext, 'search' | 'help' | 'channels' | 'bots'>;
/** What a command does with its words. */
type Run = (chat: Chat, buffer: Buffer, words: string[], ctx: CommandContext, verb: string) => void;

const keepUnsent = (chat: Chat) => () => {
  chat.toast(t('chat.notSent'), 'error');
  return false;
};

function rawLine(chat: Chat, arg: string): void {
  if (!arg) return;
  // Not even this way does a plain text get into an encrypted
  // conversation by mistake: not with tags before the command, to the
  // operators of a channel only, or to somebody whose conversation is
  // closed either.
  const words = arg.split(' ').filter(Boolean);
  const [verb = '', targets = ''] = words.slice(words.findIndex((w) => !/^[@:]/.test(w)));
  if (/^(privmsg|notice|tagmsg)$/i.test(verb)) for (const name of targets.split(',').filter(Boolean)) refuseReadable(chat, chat.wholeChannel(name));
  const [cmd = '', ...params] = arg.split(' ');
  const trailing = arg.indexOf(' :');
  if (trailing === -1) chat.client.send(cmd.toUpperCase(), params);
  else chat.client.send(cmd.toUpperCase(), [...arg.slice(0, trailing).split(' ').slice(1), arg.slice(trailing + 2)]);
}

/** Fail if the conversation `name` is encrypted, or may be. */
function refuseReadable(chat: Chat, name: string): void {
  const buffer = chat.conversation(name);
  const how = chat.encryption.decide(buffer);
  if (how === 'plain') return;
  if (how === 'seal') throw new Error(t('crypt.raw', { target: buffer.name.peek() }));
  void chat.encryption.decided(buffer).catch(() => undefined);
  throw new Error(t('bots.notYet'));
}

const message: Run = (chat, _buffer, [nick, ...words]) => {
  if (!nick) return;
  chat.openQuery(nick);
  const text = words.join(' ');
  if (text) chat.say(chat.buffer(nick, 'query'), text, undefined, {}, keepUnsent(chat));
};
const join: Run = (chat, _buffer, [channel, key]) => {
  if (channel) chat.join(channel, key);
};
const leave: Run = (chat, buffer, words) => chat.part(buffer, words.join(' '));
const raw: Run = (chat, _buffer, words) => rawLine(chat, words.join(' '));
const ignore: Run = (chat, _buffer, [nick], _ctx, verb) => {
  if (!nick) throw needs(verb);
  // (The server is told `nick!*@*`: with `*` it would drop everybody's.)
  if (verb === 'ignore' && /[!@*?,]/.test(nick)) throw new Error(t('login.badNick', { nick }));
  ignorePerson(chat, nick, undefined, verb === 'ignore');
};

const RUNS: ReadonlyMap<string, Run> = new Map<string, Run>([
  ['join', join],
  ['j', join],
  ['part', leave],
  ['leave', leave],
  ['msg', message],
  ['query', message],
  ['nick', (chat, _buffer, [nick]) => void (nick && chat.client.send('NICK', [nick]))],
  ['away', (chat, _buffer, words) => void chat.client.send('AWAY', words.join(' ') ? [words.join(' ')] : [])],
  ['back', (chat) => void chat.client.send('AWAY', [])],
  ['topic', (chat, buffer, words) => void chat.client.send('TOPIC', [buffer.name.peek(), ...(words.join(' ') ? [words.join(' ')] : [])])],
  ['me', (chat, buffer, words) => chat.say(buffer, `/me ${words.join(' ')}`, undefined, {}, keepUnsent(chat))],
  ['quote', raw],
  ['raw', raw],
  ['list', (_chat, _buffer, words, ctx) => ctx.channels?.(words.join(' '))],
  ['ignore', ignore],
  ['unignore', ignore],
  ['search', (_chat, _buffer, words, ctx) => ctx.search?.(words.join(' '))],
  ['help', (_chat, _buffer, _words, ctx) => ctx.help?.()],
  ['bots', (_chat, buffer, _words, ctx) => void (buffer.kind === 'channel' && ctx.bots?.())],
]);

export function command(chat: Chat, buffer: Buffer, line: string, ctx: CommandContext = {}): void {
  const [typed = '', ...words] = line.split(' ');
  const verb = typed.toLowerCase();
  const run = RUNS.get(verb);
  if (run) return run(chat, buffer, words, ctx, verb);
  if (channelCommand(chat, buffer, verb, words)) return;
  if (buffer.kind !== 'server' && chat.bots.call(chat.placeOf(buffer), typed, words.join(' ').trim(), isOwnCommand)) return;
  // The text is given back (see the composer).
  throw new Error(t('chat.unknownCommand', { command: `/${typed}`, known: COMMANDS.map((c) => `/${c.name}`).join(' ') }));
}
