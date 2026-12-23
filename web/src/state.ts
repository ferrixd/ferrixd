/**
 * The chat model: buffers (server, channels, queries) with their lines,
 * members, topic, unread state and typing indicators, kept in bQuery
 * signals and driven by an {@link IrcClient}.
 */

import { batch, effect, signal, type Signal } from '@bquery/bquery/reactive';

import { isCallFailure } from './calls/codes';
import { t } from './i18n';
import type { Batch, IrcClient } from './irc/client';
import { type Message, formatTime, parseTime } from './irc/message';
import { ACTION_OVERHEAD, type MultilinePiece, multilinePieces, splitStandalone } from './irc/split';
import { Profiles } from './profiles';
import { VOICE_TAG, type VoiceMeta, decodeVoice } from './voice';

/** Numerics kept out of the server buffer: machine-readable lines (004
 * server modes, 005 ISUPPORT) and replies other views show (names, channel
 * modes, creation and topic times). */
const QUIET_NUMERICS = new Set([4, 5, 324, 329, 333, 353, 366]);
/** Numerics shown by their text alone (their counts are in it). */
const TEXT_ONLY = new Set([265, 266]);

export type LineKind =
  | 'privmsg'
  | 'notice'
  | 'action'
  | 'join'
  | 'part'
  | 'quit'
  | 'kick'
  | 'nick'
  | 'topic'
  | 'mode'
  | 'info'
  | 'error';

export interface Line {
  /** Stable key: msgid, or a local id. */
  key: string;
  msgid?: string;
  time: number;
  kind: LineKind;
  nick: string;
  account?: string;
  text: string;
  self: boolean;
  highlight: boolean;
  replyTo?: string;
  reactions: Record<string, string[]>;
  redacted: boolean;
  /** A voice message's duration and waveform (`+ferrix.chat/voice`). */
  voice?: VoiceMeta;
}

/** A message of ours on its way: shown below the conversation until the
 * server has it, and kept there, to try again, when it does not. */
export interface Outgoing {
  id: number;
  text: string;
  time: number;
  replyTo?: string;
  tags: Record<string, string>;
  /** A `/me`: `text` starts with the command (a plain one may look like it,
   * once only its last line is left). */
  action: boolean;
  state: 'sending' | 'failed';
  /** Why it failed. */
  reason: string;
  /** It went out, but its answer never came: the server may have it. */
  unconfirmed: boolean;
  /** The parts of it (a long text goes out as several messages) without an
   * answer yet; `text` is what they say together. */
  missing: string[];
}

/** What is left of a message of ours once its part `text` has arrived: null
 * when that was all of it. */
function without(message: Outgoing, text: string): Outgoing | null {
  const at = message.missing.indexOf(text);
  if (at < 0) return message;
  const missing = message.missing.filter((_, i) => i !== at);
  if (!missing.length) return null;
  return { ...message, missing, text: message.action ? `/me ${missing.join('')}` : missing.join('\n') };
}

export interface Member {
  nick: string;
  prefix: string;
  away: boolean;
  account?: string;
}

export type BufferKind = 'server' | 'channel' | 'query';

/** Most lines kept per buffer. */
export const MAX_LINES = 1000;
/** Lines asked for per history request. */
export const HISTORY_PAGE = 50;
const TYPING_MS = 6000;
/** How long a sent message may wait for the server's answer. */
const SEND_TIMEOUT_MS = 30_000;
/** How long a history request may take. */
const HISTORY_TIMEOUT_MS = 20_000;
/** Pages fetched at most to close a gap after a reconnect. */
const GAP_PAGES = 10;

let localSeq = 0;
const localKey = () => `local-${++localSeq}`;

/** `current` with a page of history in it. Sorting by time alone cannot order
 * messages of the very same millisecond: the page's own order does, around
 * the messages both have. */
function withPage(current: readonly Line[], page: readonly Line[], known: ReadonlySet<string | undefined>, place: 'latest' | 'before'): Line[] {
  const ahead = new Map<string, Line[]>();
  let run: Line[] = [];
  let last: string | undefined;
  for (const line of page) {
    if (line.msgid && known.has(line.msgid)) {
      ahead.set(line.msgid, run);
      last = line.msgid;
      run = [];
    } else run.push(line);
  }
  const merged = place === 'before' && !last ? [...run] : [];
  for (const line of current) {
    if (line.msgid) merged.push(...(ahead.get(line.msgid) ?? []));
    merged.push(line);
    if (last && line.msgid === last) merged.push(...run);
  }
  if (place === 'latest' && !last) merged.push(...run);
  return merged;
}

interface Gap {
  until: number;
  /** Of the message at `until`, to tell it from others of that moment. */
  msgid: string | undefined;
  pages: number;
}

/** Whether this page of history leaves some of the gap open. */
function open(gap: Gap, page: readonly Line[]): boolean {
  const oldest = page[0];
  if (!oldest || gap.pages <= 0 || (gap.msgid && page.some((l) => l.msgid === gap.msgid))) return false;
  return gap.msgid ? oldest.time >= gap.until : oldest.time > gap.until;
}

export class Buffer {
  readonly name: Signal<string>;
  readonly lines = signal<Line[]>([]);
  readonly members = signal<Map<string, Member>>(new Map());
  readonly topic = signal('');
  readonly unread = signal(0);
  readonly highlights = signal(0);
  readonly typing = signal<string[]>([]);
  readonly joined = signal(false);
  readonly historyDone = signal(false);
  readonly loadingHistory = signal(false);
  /** The last history request got no answer, or a refusal. */
  readonly historyFailed = signal(false);
  /** Our messages the server has not confirmed (yet). */
  readonly outgoing = signal<Outgoing[]>([]);
  /** The message (by ID) the view should go to. */
  readonly jump = signal<string | null>(null);
  /** While a reconnect's history is fetched: the newest message we had
   * before it, and the pages left to reach it. */
  gap: Gap | null = null;
  /** The history request that is out or failed: the page before a message
   * (as the protocol names it), or the latest one. */
  request: { before: string | null; gap: Gap | null } | null = null;
  private historyTimer: ReturnType<typeof setTimeout> | undefined;
  readonly readMarker = signal(0);
  private readonly typingTimers = new Map<string, ReturnType<typeof setTimeout>>();

  constructor(
    name: string,
    readonly kind: BufferKind,
  ) {
    this.name = signal(name);
  }

  /** Merge lines in, deduplicating by msgid and keeping time order. `page`:
   * they are a page of history (the latest, or one before what is there),
   * not something that just happened. */
  add(lines: Line[], countUnread: boolean, page?: 'latest' | 'before'): void {
    if (!lines.length) return;
    const current = this.lines.peek();
    const known = new Set(current.map((l) => l.msgid).filter(Boolean));
    const fresh = lines.filter((l) => !l.msgid || !known.has(l.msgid));
    if (!fresh.length) return;
    const merged = page ? withPage(current, lines, known, page) : [...current, ...fresh];
    const first = page ? 1 : Math.max(1, current.length);
    if (merged.some((l, i) => i >= first && merged[i - 1]!.time > l.time)) merged.sort((a, b) => a.time - b.time);
    batch(() => {
      this.lines.value = merged.slice(-MAX_LINES);
      if (countUnread) {
        const marker = this.readMarker.peek();
        const counted = fresh.filter((l) => !l.self && l.time > marker && isMessage(l.kind));
        this.unread.value += counted.length;
        this.highlights.value += counted.filter((l) => l.highlight).length;
      }
    });
  }

  /** A history request is out (`true`), answered (`false`) or failed. */
  setLoading(state: boolean | 'failed'): void {
    clearTimeout(this.historyTimer);
    if (state === true) this.historyTimer = setTimeout(() => this.setLoading('failed'), HISTORY_TIMEOUT_MS);
    batch(() => {
      this.loadingHistory.value = state === true;
      this.historyFailed.value = state === 'failed';
    });
  }

  update(key: string, fn: (line: Line) => Line): void {
    this.lines.value = this.lines.peek().map((l) => (l.msgid === key || l.key === key ? fn(l) : l));
  }

  setTyping(nick: string, active: boolean): void {
    clearTimeout(this.typingTimers.get(nick));
    const others = this.typing.peek().filter((n) => n !== nick);
    if (active) {
      this.typing.value = [...others, nick];
      this.typingTimers.set(
        nick,
        setTimeout(() => this.setTyping(nick, false), TYPING_MS),
      );
    } else {
      this.typing.value = others;
    }
  }

  setMembers(fn: (members: Map<string, Member>) => void): void {
    const next = new Map(this.members.peek());
    fn(next);
    this.members.value = next;
  }

  markRead(time: number): void {
    batch(() => {
      if (time > this.readMarker.peek()) this.readMarker.value = time;
      this.unread.value = 0;
      this.highlights.value = 0;
    });
  }
}

export function isMessage(kind: LineKind): boolean {
  return kind === 'privmsg' || kind === 'notice' || kind === 'action';
}

export interface Toast {
  id: number;
  kind: 'info' | 'error';
  text: string;
}

export class Chat {
  readonly buffers = signal<Buffer[]>([]);
  readonly active = signal<string>('');
  readonly toasts = signal<Toast[]>([]);
  /** Called with (buffer, line) for messages that should notify. */
  onNotify: ((buffer: Buffer, line: Line) => void) | null = null;
  private readonly byKey = new Map<string, Buffer>();
  /** A channel we asked to join and should focus once joined. */
  private pendingFocus: string | null = null;
  /** Counts the conversations opened because the user asked to join them. */
  readonly opened = signal(0);
  /** Channels asked for before the connection was ready, with their keys. */
  private readonly waitingJoins = new Map<string, string | undefined>();
  private pendingNames = new Map<string, Map<string, Member>>();
  private toastSeq = 0;
  readonly server: Buffer;
  /** Everyone's profiles (`draft/metadata-3`). */
  readonly profiles: Profiles;

  /** Reaction toggles sent but not answered yet, by buffer, message and
   * emoji: the state each one asked for, so a second click before the echo
   * takes the first one back instead of repeating it. */
  private readonly pendingReacts = new Map<string, { want: boolean; id: number; timer: ReturnType<typeof setTimeout> }>();
  /** The toggles sent and not yet echoed, per reaction, oldest first: an
   * echo answers the oldest (echoes come in the order the sends went). */
  private readonly sentReacts = new Map<string, { want: boolean; id: number }[]>();
  private nextReactId = 0;
  private nextBatchRef = 0;
  private nextOutgoing = 0;
  /** Labels of messages sent and not answered yet, with what they belong to. */
  private readonly sending = new Map<string, { buffer: Buffer; id: number; text: string }>();
  /** Reactions this client knows to be its own (acknowledged by the
   * server), by buffer, message and emoji: an anonymous channel's echo does
   * not name me, so my nick in the list cannot tell. */
  private readonly ownReacts = new Set<string>();
  /** When each reaction was seen and when each member joined (a running
   * count), so a rename moves only the reactions of the member's own
   * membership, never those of an earlier holder of the nick. */
  private reactSeq = 0;
  private readonly reactSeen = new Map<string, number>();
  private readonly joinSeen = new Map<string, number>();

  constructor(readonly client: IrcClient) {
    this.profiles = new Profiles(client);
    this.server = this.buffer('*', 'server');
    this.active.value = this.key('*');
    client.onMessage((msg) => this.handle(msg));
    client.onBatch((b) => this.handleBatch(b));
    // A toggle still waiting when the connection drops is not coming back.
    // Acknowledged ownership belongs to that connection, too.
    effect(() => {
      if (client.state.value !== 'connected') {
        this.clearPendingReact();
        this.ownReacts.clear();
        this.connectionGone();
      }
    });
  }

  /** The connection closed: nothing asked on it is answered any more. */
  private connectionGone(): void {
    for (const { buffer, id } of this.sending.values()) this.outgoingUnconfirmed(buffer, id);
    this.sending.clear();
    for (const buffer of this.buffers.peek()) {
      if (buffer.loadingHistory.peek()) buffer.setLoading(false);
      buffer.gap = null;
    }
  }

  private outgoingFailed(buffer: Buffer, id: number, reason: string, unconfirmed = false): void {
    buffer.outgoing.value = buffer.outgoing.peek().map((o) => (o.id === id ? { ...o, state: 'failed', reason, unconfirmed } : o));
  }

  /** No answer to a message, or to parts of it. */
  private outgoingUnconfirmed(buffer: Buffer, id: number): void {
    const row = buffer.outgoing.peek().find((o) => o.id === id);
    if (row?.state === 'sending') this.outgoingFailed(buffer, id, t('chat.unconfirmed'), true);
    // One part was refused, but another may have arrived.
    else if (row && [...this.sending.values()].some((s) => s.id === id)) this.outgoingFailed(buffer, id, row.reason, true);
  }

  /** Forget an unsent message. */
  discard(buffer: Buffer, id: number): void {
    for (const [label, sent] of this.sending) if (sent.id === id) this.sending.delete(label);
    buffer.outgoing.value = buffer.outgoing.peek().filter((o) => o.id !== id);
  }

  /** Send a message that failed (what is left of it) once more. */
  retry(buffer: Buffer, id: number): void {
    const message = buffer.outgoing.peek().find((o) => o.id === id);
    if (!message || message.state !== 'failed') return;
    this.discard(buffer, id);
    this.say(buffer, message.text, message.replyTo, message.tags, () => false, message.action);
  }

  /** The server's answer to a message of ours: its echo, or a refusal. */
  private answered(msg: Message, label: string): boolean {
    const sent = this.sending.get(label);
    if (!sent) return false;
    this.sending.delete(label);
    const refused = msg.command === 'FAIL' || /^[45]\d\d$/.test(msg.command);
    if (refused) {
      this.outgoingFailed(sent.buffer, sent.id, msg.params.at(-1) ?? '');
    } else {
      // (Also late, or after another part was refused: only what is left is
      // sent again.)
      sent.buffer.outgoing.value = sent.buffer.outgoing.peek().flatMap((o) => (o.id === sent.id ? (without(o, sent.text) ?? []) : o));
    }
    return refused;
  }

  private clearPendingReact(key?: string): void {
    for (const [k, pending] of this.pendingReacts) {
      if (key !== undefined && k !== key) continue;
      clearTimeout(pending.timer);
      this.pendingReacts.delete(k);
    }
    if (key === undefined) this.sentReacts.clear();
  }

  /** A refused send to `target` (no such nick or channel, cannot send):
   * replies come in the order the requests went out, so it answers the
   * oldest toggle still waiting there, and only that one. */
  private clearOldestPendingReactTo(target: string): void {
    const prefix = `${this.key(target)}\0`;
    let oldest: [string, number] | undefined;
    for (const [k, pending] of this.pendingReacts) {
      if (k.startsWith(prefix) && (!oldest || pending.id < oldest[1])) oldest = [k, pending.id];
    }
    if (oldest) this.clearPendingReact(oldest[0]);
    // The refused send is never echoed: it leaves the queue of sends.
    let first: [string, number] | undefined;
    for (const [k, sent] of this.sentReacts) {
      const head = sent[0];
      if (k.startsWith(prefix) && head && (!first || head.id < first[1])) first = [k, head.id];
    }
    if (first) {
      const sent = this.sentReacts.get(first[0]);
      sent?.shift();
      if (!sent?.length) this.sentReacts.delete(first[0]);
    }
  }

  /** Note when `nick`'s `emoji` reaction to `msgid` in `buffer` was seen. */
  private noteReaction(bufferKey: string, msgid: string, emoji: string, nick: string): void {
    const key = `${bufferKey}\0${msgid}\0${emoji}\0${this.client.fold(nick)}`;
    this.reactSeen.delete(key);
    this.reactSeen.set(key, ++this.reactSeq);
    // Bounded: the oldest notes go first (a rename then leaves those
    // reactions where they are, the safe side).
    while (this.reactSeen.size > 5000) {
      const first = this.reactSeen.keys().next().value;
      if (first === undefined) break;
      this.reactSeen.delete(first);
    }
  }

  key(name: string): string {
    return name === '*' ? '*' : this.client.fold(name);
  }

  find(name: string): Buffer | undefined {
    return this.byKey.get(this.key(name));
  }

  buffer(name: string, kind: BufferKind): Buffer {
    const key = this.key(name);
    let buf = this.byKey.get(key);
    if (!buf) {
      buf = new Buffer(name, kind);
      this.byKey.set(key, buf);
      this.buffers.value = sortBuffers([...this.buffers.peek(), buf]);
    }
    return buf;
  }

  remove(name: string): void {
    const key = this.key(name);
    const buf = this.byKey.get(key);
    if (!buf || buf.kind === 'server') return;
    this.byKey.delete(key);
    this.buffers.value = this.buffers.peek().filter((b) => b !== buf);
    if (this.active.peek() === key) this.active.value = '*';
  }

  activeBuffer(): Buffer {
    return this.byKey.get(this.active.value) ?? this.server;
  }

  /** Show a notice for a moment; errors stay longer (both can be closed). */
  toast(text: string, kind: Toast['kind'] = 'info'): void {
    const id = ++this.toastSeq;
    this.toasts.value = [...this.toasts.peek(), { id, kind, text }].slice(-4);
    setTimeout(() => this.dismissToast(id), kind === 'error' ? 12_000 : 6000);
  }

  dismissToast(id: number): void {
    this.toasts.value = this.toasts.peek().filter((toast) => toast.id !== id);
  }

  /** Channels we are (or were, before a disconnect) in. */
  joinedChannels(): string[] {
    return this.buffers
      .peek()
      .filter((b) => b.kind === 'channel' && b.joined.peek())
      .map((b) => b.name.peek());
  }

  private me(nick: string | undefined): boolean {
    return nick !== undefined && this.client.fold(nick) === this.client.fold(this.client.nick.peek());
  }

  private mentions(text: string): boolean {
    const nick = this.client.nick.peek();
    if (!nick) return false;
    const escaped = nick.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    return new RegExp(`(^|[^\\w])${escaped}($|[^\\w])`, 'i').test(text);
  }

  private line(msg: Message, kind: LineKind, text: string): Line {
    const nick = msg.source?.name ?? '';
    const line: Line = {
      key: msg.tags.msgid ?? localKey(),
      time: parseTime(msg.tags.time),
      kind,
      nick,
      text,
      self: this.me(nick),
      highlight: false,
      reactions: {},
      redacted: false,
    };
    if (msg.tags.msgid) line.msgid = msg.tags.msgid;
    if (msg.tags.account) line.account = msg.tags.account;
    const reply = replyTag(msg.tags);
    if (reply) line.replyTo = reply;
    const voice = decodeVoice(msg.tags[VOICE_TAG]);
    if (voice) line.voice = voice;
    if (isMessage(kind) && !line.self) line.highlight = this.mentions(text);
    return line;
  }

  /** The buffer a PRIVMSG/NOTICE/TAGMSG belongs to. */
  private targetBuffer(msg: Message): Buffer {
    const target = msg.params[0] ?? '*';
    const from = msg.source?.name ?? '*';
    if (this.client.isChannel(target)) return this.buffer(target, 'channel');
    if (target.startsWith('$') || !msg.source?.user || target === '*') return this.server;
    return this.me(from) ? this.buffer(target, 'query') : this.buffer(from, 'query');
  }

  private messageLine(msg: Message): { buffer: Buffer; line: Line } | null {
    const line = this.lineOf(msg);
    return line && { buffer: this.targetBuffer(msg), line };
  }

  private lineOf(msg: Message): Line | null {
    const notice = msg.command === 'NOTICE';
    let text = msg.params[1] ?? '';
    let kind: LineKind = notice ? 'notice' : 'privmsg';
    if (text.startsWith('\x01')) {
      const body = text.replace(/^\x01|\x01$/g, '');
      if (!body.startsWith('ACTION ')) return null; // other CTCP stays hidden
      kind = 'action';
      text = body.slice(7);
    }
    return this.line(msg, kind, text);
  }

  private info(text: string, kind: LineKind = 'info', buffer: Buffer = this.server): void {
    buffer.add(
      [
        {
          key: localKey(),
          time: Date.now(),
          kind,
          nick: '',
          text,
          self: false,
          highlight: false,
          reactions: {},
          redacted: false,
        },
      ],
      false,
    );
  }

  private visible(buffer: Buffer): boolean {
    return (
      this.byKey.get(this.active.peek()) === buffer &&
      (typeof document === 'undefined' || document.visibilityState === 'visible')
    );
  }

  private deliver(buffer: Buffer, line: Line): void {
    const seen = this.visible(buffer);
    buffer.add([line], !seen);
    if (seen && !line.self) this.markRead(buffer);
    if (!seen && !line.self && (line.highlight || buffer.kind === 'query') && isMessage(line.kind)) {
      this.onNotify?.(buffer, line);
    }
  }

  private handle(msg: Message): void {
    // A refused message says so itself, where it stands.
    if (msg.tags.label && this.answered(msg, msg.tags.label)) return;
    const handler = this.handlers.get(msg.command);
    if (handler) handler(msg, msg.params);
    else if (/^[0-9]{3}$/.test(msg.command)) this.numeric(msg);
  }

  /** What each command does to the chat; other numerics go to `numeric`. */
  private readonly handlers = new Map<string, (msg: Message, params: string[]) => void>([
    ['PRIVMSG', (msg) => this.spoken(msg)],
    ['NOTICE', (msg) => this.spoken(msg)],
    ['TAGMSG', (msg) => this.tagged(msg)],
    ['REDACT', (msg, [target = '', id = '']) => {
      const buffer = this.find(target) ?? this.find(msg.source?.name ?? '');
      buffer?.update(id, (l) => ({ ...l, redacted: true, text: '' }));
    }],
    ['JOIN', (msg) => this.joined(msg)],
    ['PART', (msg) => this.left(msg)],
    ['KICK', (msg) => this.left(msg)],
    ['QUIT', (msg) => this.quit(msg)],
    ['NICK', (msg) => this.renamed(msg)],
    ['TOPIC', (msg, [channel = '', topic = '']) => {
      this.setTopic(channel, topic)?.add([this.line(msg, 'topic', topic)], false);
    }],
    ['331', (_msg, [, channel = '']) => void this.setTopic(channel, '')],
    ['332', (_msg, [, channel = '', topic = '']) => void this.setTopic(channel, topic)],
    ['353', (msg) => this.names(msg)],
    ['366', (_msg, [, channel = '']) => this.namesEnd(this.key(channel))],
    ['MODE', (msg, [target = '', ...modes]) => {
      const buffer = this.find(target);
      if (buffer?.kind !== 'channel') return;
      this.applyPrefixModes(buffer, modes);
      buffer.add([this.line(msg, 'mode', modes.join(' '))], false);
    }],
    ['AWAY', (msg, params) => this.setAway(msg.source?.name ?? '', params.length > 0)],
    ['MARKREAD', (msg) => this.markedRead(msg)],
    ['RENAME', (msg) => this.channelRenamed(msg)],
    ['INVITE', (msg, [, channel = '']) => {
      const text = t('chat.invited', { nick: msg.source?.name ?? '', channel });
      this.toast(text);
      this.info(text);
    }],
    ['FAIL', (_msg, params) => this.failed(params)],
    ['ERROR', (_msg, [reason]) => this.info(reason ?? t('state.disconnected'), 'error')],
    ['001', (_msg, params) => {
      this.rejoin();
      this.info(params.at(-1) ?? '');
    }],
  ]);

  /** A message or notice. */
  private spoken(msg: Message): void {
    const out = this.messageLine(msg);
    if (!out) return;
    out.buffer.setTyping(out.line.nick, false);
    this.deliver(out.buffer, out.line);
  }

  private setTopic(channel: string, topic: string): Buffer | undefined {
    const buffer = this.find(channel);
    if (buffer) buffer.topic.value = topic;
    return buffer;
  }

  /** The list of members is complete. */
  private namesEnd(channel: string): void {
    const pending = this.pendingNames.get(channel);
    this.pendingNames.delete(channel);
    const buffer = this.byKey.get(channel);
    if (buffer && pending) buffer.members.value = pending;
  }

  private setAway(nick: string, away: boolean): void {
    const folded = this.client.fold(nick);
    for (const buffer of this.buffers.peek()) {
      const member = buffer.members.peek().get(folded);
      if (member) buffer.setMembers((m) => m.set(folded, { ...member, away }));
    }
  }

  private failed(p: string[]): void {
    // Call failures are reported by the call UI.
    if (isCallFailure(p)) return;
    // An unset profile key is an empty field, not an error: the
    // profile store clears it (see `Profiles`).
    if (p[0] === 'METADATA' && p[1] === 'KEY_NOT_SET') return;
    if (p[0] === 'CHATHISTORY') {
      for (const b of this.buffers.peek()) if (b.loadingHistory.peek() && p.some((x) => this.key(x) === this.key(b.name.peek()))) b.setLoading('failed');
    }
    this.toast(p.at(-1) ?? t('errors.generic'), 'error');
    this.info(`${p[0]} ${p[1]}: ${p.at(-1)}`, 'error');
  }

  /** A typing notice or a reaction. */
  private tagged(msg: Message): void {
    // Call signalling is the call manager's, never a conversation.
    if ('+ferrix.chat/call' in msg.tags) return;
    const buffer = this.targetBuffer(msg);
    const nick = msg.source?.name ?? '';
    const typing = msg.tags['+typing'];
    if (typing !== undefined && !this.me(nick)) buffer.setTyping(nick, typing === 'active');
    const react = msg.tags['+draft/react'];
    const unreact = msg.tags['+draft/unreact'];
    const target = replyTag(msg.tags);
    if ((react || unreact) && target) this.reaction(msg, buffer, target, react, unreact);
  }

  /** Somebody joined a channel, maybe me. */
  private joined(msg: Message): void {
    const p = msg.params;
    const channel = p[0] ?? '';
    const nick = msg.source?.name ?? '';
    const buffer = this.buffer(channel, 'channel');
    if (this.me(nick)) {
      buffer.joined.value = true;
      buffer.name.value = channel;
      this.saveChannels();
      this.requestHistory(buffer);
      if (this.active.peek() === '*' || this.pendingFocus === this.key(channel)) {
        this.active.value = this.key(channel);
        if (this.pendingFocus !== null) this.opened.value++;
        this.pendingFocus = null;
      }
    } else {
      buffer.setMembers((m) => {
        const member: Member = { nick, prefix: '', away: false };
        const account = p[1];
        if (account && account !== '*') member.account = account;
        m.set(this.client.fold(nick), member);
      });
      // A new membership: reactions seen before it are not this user's.
      this.joinSeen.set(`${this.key(channel)}\0${this.client.fold(nick)}`, this.reactSeq);
      buffer.add([this.line(msg, 'join', '')], false);
    }
  }

  private quit(msg: Message): void {
    const p = msg.params;
    const nick = msg.source?.name ?? '';
    const folded = this.client.fold(nick);
    for (const buffer of this.buffers.peek()) {
      if (buffer.members.peek().has(folded)) {
        buffer.setMembers((m) => m.delete(folded));
        buffer.add([this.line(msg, 'quit', p[0] ?? '')], false);
      }
    }
  }

  /** Somebody changed their nick. */
  private renamed(msg: Message): void {
    const p = msg.params;
    const from = msg.source?.name ?? '';
    const to = p[0] ?? '';
    const folded = this.client.fold(from);
    for (const buffer of this.buffers.peek()) {
      const member = buffer.members.peek().get(folded);
      if (member) {
        buffer.setMembers((m) => {
          m.delete(folded);
          m.set(this.client.fold(to), { ...member, nick: to });
        });
        buffer.add([this.line(msg, 'nick', to)], false);
      }
      this.renameReactions(buffer, member, from, to);
    }
    const query = this.byKey.get(folded);
    if (query && query.kind === 'query') {
      this.byKey.delete(folded);
      this.byKey.set(this.client.fold(to), query);
      query.name.value = to;
      if (this.active.peek() === folded) this.active.value = this.client.fold(to);
    }
  }

  private names(msg: Message): void {
    const p = msg.params;
    const channel = this.key(p[2] ?? '');
    const pending = this.pendingNames.get(channel) ?? new Map<string, Member>();
    const prefixes = this.prefixChars();
    for (const raw of (p[3] ?? '').split(' ').filter(Boolean)) {
      let i = 0;
      while (i < raw.length && prefixes.includes(raw[i] ?? '')) i++;
      const nick = raw.slice(i).split('!')[0] ?? '';
      pending.set(this.client.fold(nick), { nick, prefix: raw.slice(0, i), away: false });
    }
    this.pendingNames.set(channel, pending);
  }

  /** Another device of mine read up to here. */
  private markedRead(msg: Message): void {
    const p = msg.params;
    const buffer = this.find(p[0] ?? '');
    const stamp = (p[1] ?? '').replace(/^timestamp=/, '');
    if (buffer && stamp && stamp !== '*') {
      const time = parseTime(stamp);
      buffer.readMarker.value = Math.max(buffer.readMarker.peek(), time);
      const unread = buffer.lines.peek().filter((l) => !l.self && isMessage(l.kind) && l.time > time);
      buffer.unread.value = unread.length;
      buffer.highlights.value = unread.filter((l) => l.highlight).length;
    }
  }

  private channelRenamed(msg: Message): void {
    const p = msg.params;
    const buffer = this.find(p[0] ?? '');
    if (buffer) {
      const oldKey = this.key(p[0] ?? '');
      this.byKey.delete(oldKey);
      this.byKey.set(this.key(p[1] ?? ''), buffer);
      buffer.name.value = p[1] ?? '';
      if (this.active.peek() === oldKey) this.active.value = this.key(p[1] ?? '');
      this.saveChannels();
    }
  }

  /** Somebody left a channel or was removed from it, maybe me. */
  private left(msg: Message): void {
    const p = msg.params;
    const channel = p[0] ?? '';
    const buffer = this.find(channel);
    if (!buffer) return;
    const gone = msg.command === 'KICK' ? (p[1] ?? '') : (msg.source?.name ?? '');
    const reason = (msg.command === 'KICK' ? p[2] : p[1]) ?? '';
    if (this.me(gone)) {
      buffer.joined.value = false;
      buffer.setMembers((m) => m.clear());
      this.saveChannels();
      if (msg.command === 'KICK') this.toast(t('chat.kickedYou', { nick: msg.source?.name ?? '', channel, reason: reason ? `: ${reason}` : '' }), 'error');
    } else {
      buffer.setMembers((m) => m.delete(this.client.fold(gone)));
    }
    const line = this.line(msg, msg.command === 'KICK' ? 'kick' : 'part', reason);
    if (msg.command === 'KICK') line.text = `${gone}${reason ? `: ${reason}` : ''}`;
    buffer.add([line], false);
  }

  /** The reactions of a renamed user in one conversation follow the nick. */
  private renameReactions(buffer: Buffer, member: Member | undefined, from: string, to: string): void {
    const folded = this.client.fold(from);
    // (The client may have taken the new nick already.)
    const me = this.client.fold(this.client.nick.peek());
    const selfRename = folded === me || this.client.fold(to) === me;
    // Reactions follow the nick, so the renamed user can still take
    // theirs back (and is not counted twice): one pass, one update.
    // Only where that user is known to be (a channel they are in,
    // their query): an old reaction elsewhere may be of someone who
    // held the nick before.
    // Oneself reacts in every query (whose name is the peer's).
    // (Oneself also in a channel kept after leaving it, whose member
    // list is empty.)
    const theirs = !!member || (selfRename && buffer.kind !== 'server') || (buffer.kind === 'query' && this.client.fold(buffer.name.peek()) === folded);
    // In a channel, only reactions seen since the member joined (one
    // made before by an earlier holder of the nick stays with it).
    const bufferKey = this.key(buffer.name.peek());
    const joined = member && !selfRename ? this.joinSeen.get(`${bufferKey}\0${folded}`) : undefined;
    // The membership boundary moves with the member (whether or not
    // they reacted); a boundary left under the new nick by an
    // earlier holder is not theirs. A case-only rename keeps it.
    if (member && !selfRename && this.client.fold(to) !== folded) {
      const newKey = `${bufferKey}\0${this.client.fold(to)}`;
      this.joinSeen.delete(`${bufferKey}\0${folded}`);
      if (joined !== undefined) this.joinSeen.set(newKey, joined);
      else this.joinSeen.delete(newKey);
    }
    const ofThisMembership = (msgid: string | undefined, emoji: string) =>
      joined === undefined || (msgid !== undefined && (this.reactSeen.get(`${bufferKey}\0${msgid}\0${emoji}\0${folded}`) ?? -1) > joined);
    const reactedBy = (l: Line) =>
      Object.entries(l.reactions).some(([emoji, nicks]) => ofThisMembership(l.msgid, emoji) && nicks.some((n) => this.client.fold(n) === folded));
    const lines = buffer.lines.peek();
    if (theirs && lines.some(reactedBy)) {
      buffer.lines.value = lines.map((l) => {
        if (!reactedBy(l)) return l;
        const reactions = Object.fromEntries(
          Object.entries(l.reactions).map(([emoji, nicks]) => {
            if (!ofThisMembership(l.msgid, emoji)) return [emoji, nicks];
            if (l.msgid !== undefined) {
              const from = `${bufferKey}\0${l.msgid}\0${emoji}\0${folded}`;
              const seen = this.reactSeen.get(from);
              if (seen !== undefined) {
                this.reactSeen.delete(from);
                this.reactSeen.set(`${bufferKey}\0${l.msgid}\0${emoji}\0${this.client.fold(to)}`, seen);
              }
            }
            const renamed = nicks.map((n) => (this.client.fold(n) === folded ? to : n));
            return [emoji, renamed.filter((n, i) => renamed.findIndex((m) => this.client.fold(m) === this.client.fold(n)) === i)];
          }),
        );
        return { ...l, reactions };
      });
    }
  }

  /** `react` was added to, or `unreact` taken from, a message. */
  private reaction(msg: Message, buffer: Buffer, target: string, react: string | undefined, unreact: string | undefined): void {
    const nick = msg.source?.name ?? '';
    const emoji = (react || unreact) as string;
    const bufferKey = this.key(buffer.name.peek());
    const ownKey = `${bufferKey}\0${target}\0${emoji}`;
    // Mine: by nick, or the echo of my own waiting toggle (in an
    // anonymous channel the echo's sender is not my nick).
    const anonymousEcho = msg.source?.user === 'anonymous' && this.client.fold(nick) === 'anonymous';
    const mine = this.me(nick) || anonymousEcho;
    const answers = mine && this.answersToggle(ownKey, !!react);
    if (this.me(nick) || answers) {
      if (react) this.ownReacts.add(ownKey);
      else this.ownReacts.delete(ownKey);
    }
    if (react) {
      this.noteReaction(bufferKey, target, react, nick);
      buffer.update(target, (l) => withReaction(l, react, nick, (n) => this.client.fold(n)));
    } else if (unreact) {
      buffer.update(target, (l) => withoutReaction(l, unreact, nick, (n) => this.client.fold(n)));
    }
  }

  /** Whether the echo of a reaction set (`on`) or taken back answers the
   * oldest toggle still unechoed (rapid clicks queue several), which then
   * waits no more. */
  private answersToggle(ownKey: string, on: boolean): boolean {
    const sent = this.sentReacts.get(ownKey);
    if (!sent || sent[0]?.want !== on) return false;
    sent.shift();
    if (!sent.length) {
      this.sentReacts.delete(ownKey);
      // The last one answered: nothing waits any more.
      if (this.pendingReacts.get(ownKey)?.want === on) this.clearPendingReact(ownKey);
    }
    return true;
  }

  private numeric(msg: Message): void {
    const code = Number(msg.command);
    // A refused send to a target (no such nick or channel, cannot send to
    // it) answers the reaction toggles waiting on that target: none of
    // them will come back as an echo.
    if ((code === 401 || code === 403 || code === 404) && msg.params[1]) this.clearOldestPendingReactTo(msg.params[1]);
    // Replies whose leading parameters are counts already repeated in the
    // text (265/266: "1 1 :Current local users 1, max 1") show the text.
    const text = TEXT_ONLY.has(code) ? (msg.params.at(-1) ?? '') : msg.params.slice(1).join(' ');
    // Errors (4xx/5xx) surface as toasts; the rest goes to the server buffer.
    // 422 (no MOTD) is routine, and so is 433 (nick in use) while
    // connecting, where the client picks another nick by itself.
    if (code === 433 && this.client.state.peek() !== 'connected') return;
    if (code >= 400 && code < 600 && code !== 422) {
      this.toast(msg.params.at(-1) ?? text, 'error');
      this.info(text, 'error');
    } else if (!QUIET_NUMERICS.has(code) && !(code >= 760 && code <= 775)) {
      // (760–775: metadata replies, which the profile store reads.)
      this.info(text);
    }
  }

  private prefixChars(): string {
    const prefix = this.client.isupport.get('PREFIX') ?? '(ov)@+';
    return prefix.split(')')[1] ?? '@+';
  }

  private applyPrefixModes(buffer: Buffer, args: string[]): void {
    const prefix = this.client.isupport.get('PREFIX') ?? '(ov)@+';
    const [modes = 'ov', chars = '@+'] = prefix.replace('(', '').split(')');
    const [listModes = '', alwaysArg = '', setArg = ''] = (this.client.isupport.get('CHANMODES') ?? 'beI,k,l,').split(',');
    let adding = true;
    let argIndex = 1;
    for (const c of args[0] ?? '') {
      if (c === '+' || c === '-') {
        adding = c === '+';
        continue;
      }
      const needs = modes.includes(c) || listModes.includes(c) || alwaysArg.includes(c) || (adding && setArg.includes(c));
      const arg = needs ? args[argIndex++] : undefined;
      const idx = modes.indexOf(c);
      if (idx === -1 || !arg) continue;
      const folded = this.client.fold(arg);
      const member = buffer.members.peek().get(folded);
      if (!member) continue;
      const char = chars[idx] ?? '';
      let next = member.prefix.replace(char, '');
      if (adding) next = [...chars].filter((ch) => ch === char || next.includes(ch)).join('');
      buffer.setMembers((m) => m.set(folded, { ...member, prefix: next }));
    }
  }

  /** The chat lines of stored messages (a history page, search results),
   * without adding them to a conversation. */
  historyLines(messages: readonly Message[]): Line[] {
    const lines: Line[] = [];
    for (const m of messages) {
      if (m.command !== 'PRIVMSG' && m.command !== 'NOTICE') continue;
      const line = this.lineOf(m);
      if (line) lines.push(line);
    }
    return lines;
  }

  private handleBatch(b: Batch): void {
    if (b.type !== 'chathistory') {
      for (const m of b.messages) this.handle(m);
      return;
    }
    const target = b.params[0] ?? '';
    const buffer = this.find(target) ?? (this.client.isChannel(target) ? this.buffer(target, 'channel') : this.buffer(target, 'query'));
    const lines = this.historyLines(b.messages);
    const full = b.messages.length >= HISTORY_PAGE;
    // After a reconnect: everything missed, not only the newest page.
    const { gap } = buffer;
    const place = buffer.request && !buffer.request.before ? 'latest' : 'before';
    buffer.gap = null;
    buffer.request = null;
    const known = new Set(buffer.lines.peek().map((l) => l.msgid));
    batch(() => {
      buffer.add(lines, false, place);
      buffer.setLoading(false);
      this.dropConfirmed(buffer, lines.filter((l) => !l.msgid || !known.has(l.msgid)));
      if (gap && full && open(gap, lines)) {
        this.requestBefore(buffer, lines[0]!, { ...gap, pages: gap.pages - 1 });
      } else if (!full && !gap) buffer.historyDone.value = true;
      const marker = buffer.readMarker.peek();
      const unread = buffer.lines.peek().filter((l) => !l.self && isMessage(l.kind) && l.time > marker);
      if (!this.visible(buffer)) {
        buffer.unread.value = unread.length;
        buffer.highlights.value = unread.filter((l) => l.highlight).length;
      }
    });
    // Shown already, the missed messages of a reconnect included.
    if (this.visible(buffer) && !buffer.gap) this.markRead(buffer);
  }

  /** Unconfirmed messages of ours that turned up in the history were sent
   * after all. */
  private dropConfirmed(buffer: Buffer, lines: Line[]): void {
    const own = lines.filter((l) => l.self);
    const waiting = buffer.outgoing.peek();
    if (!own.length || !waiting.some((o) => o.unconfirmed)) return;
    buffer.outgoing.value = waiting.flatMap((o) => {
      let left: Outgoing | null = o;
      for (const text of o.unconfirmed ? o.missing : []) {
        // (A minute for a server whose clock is behind.)
        const at = own.findIndex((l) => l.text === text && l.time > o.time - 60_000);
        if (at < 0) continue;
        own.splice(at, 1);
        left = left && without(left, text);
      }
      return left ?? [];
    });
  }

  // ----- actions ---------------------------------------------------------

  /** Ask for the latest history (and the read marker) of a buffer. */
  requestHistory(buffer: Buffer): void {
    const name = buffer.name.peek();
    if (this.client.has('draft/read-marker')) this.client.send('MARKREAD', [name]);
    if (!this.client.has('draft/chathistory')) return;
    const newest = buffer.lines.peek().findLast((l) => isMessage(l.kind));
    // A gap that was still being closed stays one.
    const before = buffer.request?.gap;
    const gap = newest && { until: newest.time, msgid: newest.msgid, pages: GAP_PAGES };
    this.askHistory(buffer, null, gap && before && before.until <= gap.until ? { ...before, pages: GAP_PAGES } : (gap ?? null));
  }

  private askHistory(buffer: Buffer, before: string | null, gap: Gap | null): void {
    buffer.gap = gap;
    buffer.request = { before, gap };
    buffer.setLoading(true);
    this.client.send('CHATHISTORY', [before ? 'BEFORE' : 'LATEST', buffer.name.peek(), before ?? '*', String(HISTORY_PAGE)]);
  }

  private requestBefore(buffer: Buffer, line: Line, gap: Gap | null = null): void {
    this.askHistory(buffer, line.msgid ? `msgid=${line.msgid}` : `timestamp=${formatTime(line.time)}`, gap);
  }

  /** Load the page before the oldest line we have, or what failed to load. */
  loadOlder(buffer: Buffer): void {
    if (!this.client.has('draft/chathistory') || buffer.loadingHistory.peek()) return;
    if (buffer.historyFailed.peek() && buffer.request) {
      this.askHistory(buffer, buffer.request.before, buffer.request.gap);
      return;
    }
    if (buffer.historyDone.peek()) return;
    const oldest = buffer.lines.peek().find((l) => isMessage(l.kind));
    if (oldest) this.requestBefore(buffer, oldest);
    else this.askHistory(buffer, null, null);
  }

  markRead(buffer: Buffer): void {
    const last = buffer.lines.peek().findLast((l) => isMessage(l.kind));
    const time = last?.time ?? Date.now();
    const had = buffer.unread.peek() > 0 || time > buffer.readMarker.peek();
    buffer.markRead(time);
    if (had && buffer.kind !== 'server' && this.client.has('draft/read-marker')) {
      this.client.send('MARKREAD', [buffer.name.peek(), `timestamp=${formatTime(time)}`]);
    }
  }

  select(key: string): void {
    this.active.value = key;
    const buffer = this.byKey.get(key);
    if (buffer) this.markRead(buffer);
  }

  join(channel: string, key?: string): void {
    this.pendingFocus = this.key(channel);
    // Too early (the chat shows while it still connects): not lost.
    if (['connecting', 'registering'].includes(this.client.state.peek()) || !this.client.send('JOIN', key ? [channel, key] : [channel])) this.waitingJoins.set(channel, key);
  }

  part(buffer: Buffer, reason = ''): void {
    if (buffer.kind === 'channel' && buffer.joined.peek()) {
      this.client.send('PART', reason ? [buffer.name.peek(), reason] : [buffer.name.peek()]);
    }
    this.remove(buffer.name.peek());
    this.saveChannels();
  }

  openQuery(nick: string): void {
    const buffer = this.buffer(nick, 'query');
    if (!buffer.lines.peek().length) this.requestHistory(buffer);
    this.select(this.key(nick));
  }

  /**
   * Send text to a buffer: one message per line, or multiline batches.
   * Lines longer than an IRC line allows are cut: inside a batch the later
   * pieces are `draft/multiline-concat`, so they join back without a line
   * break; without multiline each piece is a message of its own.
   *
   * Until the server's echo arrives the message is shown as on its way
   * (`Buffer.outgoing`), and stays there when it is refused or never
   * confirmed. `unsent` runs (once) when it could not all go out: no
   * connection, or the connection closed while its lines waited for the
   * send bucket. The caller then has the text back, unless it returns
   * false: it stays with the outgoing messages, to be tried again.
   */
  say(buffer: Buffer, text: string, replyTo?: string, extraTags: Record<string, string> = {}, unsent?: () => boolean | void, action = isAction(text)): void {
    const target = buffer.name.peek();
    const id = ++this.nextOutgoing;
    const message: Outgoing = { id, text, time: Date.now(), tags: extraTags, action, state: 'sending', reason: '', unconfirmed: false, missing: [], ...(replyTo ? { replyTo } : {}) };
    const tracked = this.client.has('echo-message') && this.client.has('labeled-response');
    if (tracked) buffer.outgoing.value = [...buffer.outgoing.peek(), message];
    const parts: string[] = [];
    let lost = false;
    let partly = false;
    const dropped = () => {
      if (lost) return;
      lost = true;
      if (tracked && partly) {
        // Some of it went out: what has no answer stays, to be sent again.
        this.outgoingUnconfirmed(buffer, id);
        return;
      }
      this.discard(buffer, id);
      if (unsent?.() === false) buffer.outgoing.value = [...buffer.outgoing.peek(), { ...message, missing: parts, state: 'failed', reason: t('chat.notSent') }];
    };
    // The wait for the answer starts when the last line has gone out, not
    // while it waits for the send bucket.
    let timer: ReturnType<typeof setTimeout> | undefined;
    const sent = (complete: boolean) => {
      partly ||= complete;
      clearTimeout(timer);
      if (tracked && !lost) timer = setTimeout(() => this.outgoingUnconfirmed(buffer, id), SEND_TIMEOUT_MS);
    };
    const send = (command: string, params: string[], lineTags: Record<string, string> = {}) => {
      // A batch counts once it is closed.
      const complete = command === 'BATCH' ? !!params[0]?.startsWith('-') : !lineTags.batch;
      if (!this.client.send(command, params, lineTags, { dropped, sent: () => sent(complete) })) dropped();
    };
    // Each message (or batch) of the text has a label its answer repeats.
    const labelled = (lineTags: Record<string, string>, piece: string): Record<string, string> => {
      if (!tracked) return lineTags;
      const label = `m${id}.${parts.push(piece)}`;
      if (lost) return lineTags;
      this.sending.set(label, { buffer, id, text: piece });
      return { ...lineTags, label };
    };
    const tags: Record<string, string> = { ...(replyTo ? replyTags(replyTo) : {}), ...(this.client.has('message-tags') ? extraTags : {}) };
    this.sendText(target, text, action, send, (piece) => labelled(tags, piece));
    if (tracked) buffer.outgoing.value = buffer.outgoing.peek().map((o) => (o.id === id ? { ...o, missing: parts } : o));
    if (this.client.has('message-tags')) this.client.send('TAGMSG', [target], { '+typing': 'done' });
    if (!this.client.has('echo-message')) this.deliver(buffer, this.ownLine(text, action, replyTo, decodeVoice(extraTags[VOICE_TAG])));
  }

  /** `text` as the message of ours it becomes, where no echo shows it. */
  private ownLine(text: string, action: boolean, replyTo: string | undefined, voice: VoiceMeta | null | undefined): Line {
    return {
      key: localKey(),
      time: Date.now(),
      kind: action ? 'action' : 'privmsg',
      nick: this.client.nick.peek(),
      text: action ? text.slice(4) : text,
      self: true,
      highlight: false,
      reactions: {},
      redacted: false,
      ...(replyTo ? { replyTo } : {}),
      ...(voice ? { voice } : {}),
    };
  }

  /** Send `text` to `target` in as few messages as the server allows; `tags`
   * gives each message (or batch), as it will read, its own. */
  private sendText(target: string, text: string, action: boolean, send: (command: string, params: string[], tags?: Record<string, string>) => void, tags: (piece: string) => Record<string, string>): void {
    const lines = text.replace(/\r/g, '').split('\n');
    const budget = this.client.textBudget(target);
    if (action) {
      // Each piece a whole CTCP ACTION: a batch would split the CTCP.
      for (const piece of splitStandalone(lines[0]!.slice(4), budget - ACTION_OVERHEAD)) send('PRIVMSG', [target, `\x01ACTION ${piece}\x01`], tags(piece));
      return;
    }
    if (!this.client.has('draft/multiline') || !this.client.has('batch')) {
      // Each piece a message of its own, with the formatting the text
      // had where it starts.
      for (const piece of multilinePieces(lines, budget)) {
        const whole = (piece.restore ?? '') + piece.text;
        send('PRIVMSG', [target, whole], tags(whole));
      }
      return;
    }
    const limits = this.client.multilineLimits();
    // Within the server's limits: a longer text goes out as several
    // batches rather than one the server refuses.
    for (const chunk of multilineChunks(multilinePieces(lines, Math.min(budget, limits.maxBytes)), limits)) {
      // A run of one line (one too long for a batch) is a plain message:
      // the server counts it as a full command, and so does the bucket.
      if (chunk.length === 1) {
        send('PRIVMSG', [target, chunk[0]!.text], tags(chunk[0]!.text));
        continue;
      }
      const ref = `ml${Date.now().toString(36)}${(++this.nextBatchRef).toString(36)}`;
      send('BATCH', [`+${ref}`, 'draft/multiline', target], tags(chunk.map((piece, i) => (i && !piece.concat ? '\n' : '') + piece.text).join('')));
      for (const piece of chunk) {
        send('PRIVMSG', [target, piece.text], piece.concat ? { batch: ref, 'draft/multiline-concat': '' } : { batch: ref });
      }
      send('BATCH', [`-${ref}`]);
    }
  }

  /** React with `emoji`, or take my reaction back when I already gave it. */
  react(buffer: Buffer, msgid: string, emoji: string): void {
    const me = this.client.nick.peek();
    const line = buffer.lines.peek().find((l) => l.msgid === msgid);
    const key = `${this.key(buffer.name.peek())}\0${msgid}\0${emoji}`;
    // Mine by nick (an ordinary echo), or acknowledged as mine (an
    // anonymous channel's echo names no one).
    const listed = line && Object.hasOwn(line.reactions, emoji) ? line.reactions[emoji] : undefined;
    // Acknowledged ownership only stands in for a reaction that names no
    // one (an anonymous channel's); an ordinary one is mine by my nick.
    const shown = (listed?.some((n) => this.client.fold(n) === this.client.fold(me)) ?? false) || (!!listed?.some((n) => this.client.fold(n) === 'anonymous') && this.ownReacts.has(key));
    // A toggle whose result shows already was answered.
    if (this.pendingReacts.get(key)?.want === shown) this.clearPendingReact(key);
    const mine = this.pendingReacts.get(key)?.want ?? shown;
    const tag = mine ? '+draft/unreact' : '+draft/react';
    const params = [buffer.name.peek()];
    const tags = { [tag]: emoji, ...replyTags(msgid) };
    // Each request has its own id: an older request's answer (or timeout)
    // never clears a newer one's entry.
    const id = ++this.nextReactId;
    const settle = () => {
      if (this.pendingReacts.get(key)?.id === id) this.clearPendingReact(key);
    };
    const expect = () => {
      this.clearPendingReact(key);
      // Refused or lost answers clear it too, after a while.
      this.pendingReacts.set(key, { want: !mine, id, timer: setTimeout(settle, 15_000) });
    };
    if (this.client.has('echo-message')) {
      // The echo shows the change once the server has taken it.
      if (this.client.send('TAGMSG', params, tags)) {
        expect();
        const sent = this.sentReacts.get(key) ?? [];
        // Bounded: echoes that never came (a refusal) are not kept forever.
        sent.push({ want: !mine, id });
        if (sent.length > 16) sent.shift();
        this.sentReacts.set(key, sent);
      }
      return;
    }
    // No echo: show the change here, an addition as well as a removal (so
    // the next click takes it back), but only one the server accepted.
    const fold = (n: string) => this.client.fold(n);
    const apply = () => {
      if (mine) this.ownReacts.delete(key);
      else {
        this.ownReacts.add(key);
        this.noteReaction(this.key(buffer.name.peek()), msgid, emoji, me);
      }
      buffer.update(msgid, (l) => (mine ? withoutReaction(l, emoji, me, fold) : withReaction(l, emoji, me, fold)));
    };
    if (this.client.has('labeled-response')) {
      // Its labelled answer: an ACK, or the error that refused it (a ban,
      // say). No answer at all (not connected, timed out) changes nothing.
      expect();
      void this.client.request('TAGMSG', params, tags).then((replies) => {
        settle();
        if (replies.length && !replies.some((m) => m.command === 'FAIL' || /^[45]\d\d$/.test(m.command))) apply();
      });
      return;
    }
    // Not sent (no connection): leave the line as it is.
    if (this.client.send('TAGMSG', params, tags)) apply();
  }

  redact(buffer: Buffer, msgid: string): void {
    this.client.send('REDACT', [buffer.name.peek(), msgid]);
  }

  private lastTyping = 0;
  typing(buffer: Buffer): void {
    if (!this.client.has('message-tags') || buffer.kind === 'server') return;
    const now = Date.now();
    if (now - this.lastTyping < 3000) return;
    this.lastTyping = now;
    this.client.send('TAGMSG', [buffer.name.peek()], { '+typing': 'active' });
  }

  // ----- persistence of joined channels -----------------------------------

  private saveChannels(): void {
    try {
      localStorage.setItem('ferrix.channels', JSON.stringify(this.joinedChannels()));
    } catch {
      /* storage unavailable: nothing to remember */
    }
  }

  private rejoin(): void {
    let saved: string[] = [];
    try {
      saved = JSON.parse(localStorage.getItem('ferrix.channels') ?? '[]') as string[];
    } catch {
      saved = [];
    }
    const channels = new Set([...this.joinedChannels(), ...saved]);
    // Comma-separated JOINs: one line per ~400 bytes instead of one per
    // channel, so reconnecting with many channels is not slowed by pacing.
    const utf8 = new TextEncoder();
    let batch: string[] = [];
    for (const channel of channels) {
      // Bytes, not characters: channel names may be non-ASCII.
      if (batch.length && utf8.encode(`JOIN ${[...batch, channel].join(',')}`).length > 400) {
        this.client.send('JOIN', [batch.join(',')]);
        batch = [];
      }
      batch.push(channel);
    }
    if (batch.length) this.client.send('JOIN', [batch.join(',')]);
    for (const [channel, key] of this.waitingJoins) this.client.send('JOIN', key ? [channel, key] : [channel]);
    this.waitingJoins.clear();
  }
}

function sortBuffers(buffers: Buffer[]): Buffer[] {
  const rank = { server: 0, channel: 1, query: 2 } as const;
  return buffers.sort(
    (a, b) => rank[a.kind] - rank[b.kind] || a.name.peek().localeCompare(b.name.peek(), undefined, { sensitivity: 'base' }),
  );
}

/** `line` with `nick`'s `emoji` reaction (`+draft/react`), once. */
export function withReaction<T extends { reactions: Record<string, string[]> }>(
  line: T,
  emoji: string,
  nick: string,
  fold: (name: string) => string = (name) => name.toLowerCase(),
): T {
  // Own keys only: an "emoji" such as `constructor` or `__proto__` must not
  // resolve to something inherited.
  const who = Object.hasOwn(line.reactions, emoji) ? (line.reactions[emoji] ?? []) : [];
  if (who.some((n) => fold(n) === fold(nick))) return line;
  // In place, so the reactions keep their order.
  return { ...line, reactions: { ...line.reactions, [emoji]: [...who, nick] } };
}

/** `line` without `nick`'s `emoji` reaction (`+draft/unreact`). */
export function withoutReaction<T extends { reactions: Record<string, string[]> }>(
  line: T,
  emoji: string,
  nick: string,
  fold: (name: string) => string = (name) => name.toLowerCase(),
): T {
  const who = Object.hasOwn(line.reactions, emoji) ? line.reactions[emoji] : undefined;
  if (!who) return line;
  // The server's case mapping: `[me]` and `{me}` are one nick under rfc1459.
  const rest = who.filter((n) => fold(n) !== fold(nick));
  // Rebuilt rather than assigned: `reactions['__proto__'] = …` would set
  // the object's prototype instead of a key.
  const reactions = Object.fromEntries(Object.entries(line.reactions).filter(([e]) => e !== emoji));
  return { ...line, reactions: rest.length ? { ...reactions, [emoji]: rest } : reactions };
}

/** The message a line replies to: the ratified `+reply`, or the draft name
 * older clients still send. */
export function replyTag(tags: Record<string, string>): string | undefined {
  return tags['+reply'] || tags['+draft/reply'] || undefined;
}

/** Reply tags to send: the ratified `+reply` plus `+draft/reply` for clients
 * that only know the draft. */
export function replyTags(msgid: string): Record<string, string> {
  return { '+reply': msgid, '+draft/reply': msgid };
}

const lineBytes = new TextEncoder();

/**
 * Split multiline text into runs that fit one batch each: at most
 * `maxLines` lines, and at most `maxBytes` bytes of text, counting a line
 * break between lines that are not `draft/multiline-concat` pieces. A line
 * longer than `maxBytes` on its own is a run of its own. A run never starts
 * with a concat piece (there is nothing in it to join to): one that would
 * starts a new message instead.
 */
export function multilineChunks<T extends string | MultilinePiece>(lines: readonly T[], { maxBytes, maxLines }: { maxBytes: number; maxLines: number }): T[][] {
  const chunks: T[][] = [];
  let chunk: T[] = [];
  let bytes = 0;
  for (const line of lines) {
    const text = typeof line === 'string' ? line : line.text;
    const concat = typeof line !== 'string' && line.concat;
    const size = lineBytes.encode(text).length;
    const joiner = concat ? 0 : 1;
    if (chunk.length && (chunk.length >= maxLines || bytes + joiner + size > maxBytes)) {
      chunks.push(chunk);
      chunk = [];
    }
    if (chunk.length) {
      bytes += joiner + size;
      chunk.push(line);
    } else if (typeof line !== 'string' && (concat || (line as MultilinePiece).restore)) {
      // Starting a message of its own: with the formatting the text had
      // there (room for it was left).
      const piece = line as MultilinePiece;
      const restored = (piece.restore ?? '') + piece.text;
      bytes = lineBytes.encode(restored).length;
      chunk.push({ text: restored, concat: false } as T);
    } else {
      bytes = size;
      chunk.push(line);
    }
  }
  if (chunk.length) chunks.push(chunk);
  return chunks;
}

/** Whether `text` is a `/me` action. */
function isAction(text: string): boolean {
  return text.startsWith('/me ') && !text.includes('\n');
}
