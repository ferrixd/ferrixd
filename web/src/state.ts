/**
 * The chat model: buffers (server, channels, queries) with their lines,
 * members, topic, unread state and typing indicators, kept in bQuery
 * signals and driven by an {@link IrcClient}.
 */

import { batch, effect, persistedSignal, signal, type Signal } from '@bquery/bquery/reactive';

import { isCallFailure } from './calls/codes';
import type { Kept } from './e2ee/engine';
import { type Content, FALLBACK_TEXT, MESSAGE_TAG, cutText } from './e2ee/wire';
import { type Crypt, Encryption } from './encryption';
import { plainError, whyRefused } from './errors';
import { type Cursor, type Gap, HISTORY_CONTEXT, HISTORY_END, LooseReactions, type Reaction, adopt, cursorAt, cursorOf, deletedIn, leavesOpen, selector, withPage } from './history';
import { type BotNews, readBotNews } from './channelbots';
import { BOT_CMDS, Bots, CALL_ERROR, type Place, callError, readCall } from './botcmds';
import { Workflows } from './bottools';
import { t } from './i18n';
import { IgnoreList } from './ignore';
import type { Batch, IrcClient } from './irc/client';
import { type Message, formatTime, parseTime, replyTag } from './irc/message';
import { loadModes } from './moderation';
import { Presence } from './presence';
import { type LinkPreview, previewOf } from './preview';
import { type SavedQueries, saveChannels, saveKeys, saveQueries, savedChannels, savedKeys, savedQueries } from './remember';
import { ACTION_OVERHEAD, type MultilinePiece, multilinePieces, splitStandalone } from './irc/split';
import { Profiles } from './profiles';
import { VOICE_TAG, type VoiceMeta, decodeVoice } from './voice';

/** Numerics kept out of the server buffer: machine-readable lines (004
 * server modes, 005 ISUPPORT) and replies other views show (names, channel
 * modes, creation and topic times). */
const QUIET_NUMERICS = new Set([4, 5, 324, 329, 333, 353, 366, 964, 965]);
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
  /** It came encrypted (its text is empty until it is decrypted). */
  crypt?: Crypt;
  /** The ID of a call of a bot's command: answers point to it, but the
   * server does not keep it. */
  call?: string;
  /** Only the user sees this in the channel: between them and a bot. */
  whisper?: boolean;
  /** Stands for the work of a bot that no message here started. */
  work?: string;
  /** What the server says about a link in it. */
  preview?: LinkPreview;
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
  /** Goes out encrypted, also when it is tried again. */
  sealed?: boolean;
}

/** What is left of a message of ours once its part `text` has arrived: null
 * when that was all of it. */
function without(message: Outgoing, text: string): Outgoing | null {
  const at = message.missing.indexOf(text);
  if (at < 0) return message;
  const missing = message.missing.filter((_, i) => i !== at);
  if (!missing.length) return null;
  // (An encrypted text was cut without losing its line breaks.)
  const left = missing.join(message.sealed ? '' : '\n');
  return { ...message, missing, text: message.action ? `/me ${missing.join('')}` : left };
}

export interface Member {
  nick: string;
  prefix: string;
  away: boolean;
  account?: string;
  /** Always the same object for a person while we see them, whatever nick they
   * have, and another one for whoever takes their nick. */
  who?: object;
}

export type BufferKind = 'server' | 'channel' | 'query';

/** Whether others are told that the user is typing. */
export const sendTyping = persistedSignal('ferrix.sendTyping', true);

/** Most lines kept per buffer: a window of the history, which moves on when
 * more is loaded at either end. */
export const MAX_LINES = 1000;
/** Lines asked for per history request. */
export const HISTORY_PAGE = 50;
const TYPING_MS = 6000;
/** How long a sent message may wait for the server's answer. */
const SEND_TIMEOUT_MS = 30_000;
/** How long a history request may take. */
const HISTORY_TIMEOUT_MS = 20_000;
/** What is kept for an answer, which may never come. */
const MAX_MEANWHILE = 2000;
/** Pages fetched at most to close a gap after a reconnect. */
const GAP_PAGES = 10;
/** New messages kept while the window is not at the newest one. */
const MAX_NEWER = 200;
/** How far back to look for direct conversations on a new device. */
const FIRST_LOOK_MS = 30 * 24 * 60 * 60 * 1000;
/** Conversations with news that are loaded at once; others when opened. */
const NEWS_LOADED = 20;
/** Direct conversations a `CHATHISTORY TARGETS` answer lists at most. */
const TARGETS_PAGE = 100;
/** Closed conversations remembered as closed. */
const MAX_CLOSED = 200;

let localSeq = 0;
const localKey = () => `local-${++localSeq}`;

/** A request for history: the newest page (`latest`, joined to what is there;
 * `restart`, in place of it), or the page before or after a message. */
interface HistoryRequest {
  kind: 'latest' | 'restart' | 'before' | 'after';
  from: Cursor | null;
  gap: Gap | null;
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
  /** Set while the newest messages are not loaded (the window is further
   * up): the live ones that came since. Null at the newest message. */
  readonly newer = signal<Line[] | null>(null);
  /** The channel's modes, as far as they are known, with their parameters. */
  readonly modes = signal<ReadonlyMap<string, string>>(new Map());
  /** The last history request got no answer, or a refusal. */
  readonly historyFailed = signal(false);
  /** Our messages the server has not confirmed (yet). */
  readonly outgoing = signal<Outgoing[]>([]);
  /** The message (by ID) the view should go to. */
  readonly jump = signal<string | null>(null);
  /** The user reads further up: what they look at stays, and new messages
   * wait in `newer` once the window is full. */
  reading = false;
  /** While a reconnect's history is fetched, what is still missing. */
  gap: Gap | null = null;
  /** The history request that is out or failed. */
  request: HistoryRequest | null = null;
  /** The reactions set and taken back since that request: newer than those
   * in its answer, which can come after them (it is sent as it is read). */
  meanwhile: Reaction[] = [];
  /** Who took another nick since that request: the reactions in its answer
   * may still have the old one. */
  renames: { from: string; to: string; time: number }[] = [];
  /** The ends of the window where they are not a line (a page can start with
   * a reaction, say). */
  start: Cursor | null = null;
  end: Cursor | null = null;
  readonly loose = new LooseReactions();
  /** Previews whose message is not loaded (yet), by its ID. */
  readonly previews = new Map<string, LinkPreview>();
  /** The newest messages are to be loaded once the request that is out has
   * its answer. */
  latestNext = false;
  /** The window was replaced by the newest messages: the view has to go to
   * its end, wherever it was. */
  toEnd = false;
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
   * not something that just happened. A full window drops its oldest lines,
   * or with `keep: 'oldest'` its newest. */
  add(lines: Line[], countUnread: boolean, page?: 'latest' | 'before', keep: 'newest' | 'oldest' = 'newest'): void {
    if (!lines.length) return;
    const current = page ? adopt(this.lines.peek(), lines) : this.lines.peek();
    const known = new Set(current.map((l) => l.msgid).filter(Boolean));
    const fresh = lines.filter((l) => !l.msgid || !known.has(l.msgid));
    if (!fresh.length) return;
    // Not next to what is loaded, or it would push away what is being read.
    // (The server's log has no history to load the rest from.)
    if (!page && this.kind !== 'server' && (this.newer.peek() || (this.reading && current.length >= MAX_LINES))) {
      this.wait(fresh);
      return;
    }
    const merged = page ? withPage(current, lines, known, page) : [...current, ...fresh];
    const first = page ? 1 : Math.max(1, current.length);
    if (merged.some((l, i) => i >= first && merged[i - 1]!.time > l.time)) merged.sort((a, b) => a.time - b.time);
    batch(() => {
      this.lines.value = this.fit(merged, keep);
      if (countUnread) this.count(fresh);
    });
  }

  /** `lines` within the window's size; what is dropped can be loaded again. */
  private fit(lines: Line[], keep: 'newest' | 'oldest'): Line[] {
    if (lines.length <= MAX_LINES) return lines;
    const cut = keep === 'oldest' ? MAX_LINES : lines.length - MAX_LINES;
    const [head, tail] = [lines.slice(0, cut), lines.slice(cut)];
    for (const line of keep === 'oldest' ? tail : head) this.loose.keep(line);
    if (keep === 'oldest') {
      this.end = null;
      this.newer.value ??= [];
      return head;
    }
    this.start = null;
    this.historyDone.value = false;
    return tail;
  }

  /** New messages that cannot be shown yet. */
  private wait(lines: Line[]): void {
    const waiting = this.newer.peek() ?? [];
    const known = new Set(waiting.map((l) => l.msgid).filter(Boolean));
    const fresh = lines.filter((l) => !l.msgid || !known.has(l.msgid));
    batch(() => {
      this.newer.value = [...waiting, ...fresh].slice(-MAX_NEWER);
      this.count(fresh);
    });
  }

  private count(fresh: readonly Line[]): void {
    const marker = this.readMarker.peek();
    const counted = fresh.filter((l) => !l.self && l.time > marker && isMessage(l.kind));
    this.unread.value += counted.length;
    this.highlights.value += counted.filter((l) => l.highlight).length;
  }

  /** The window reached the newest message: what waited belongs to it. */
  attach(): void {
    const waiting = this.newer.peek();
    if (!waiting) return;
    this.newer.value = null;
    this.end = null;
    if (waiting.length) this.add(waiting, false, 'latest');
  }

  /** Set aside what is known of all messages: a new window replaces them. */
  setAside(): void {
    for (const line of [...this.lines.peek(), ...(this.newer.peek() ?? [])]) this.loose.keep(line);
  }

  /** Start over with `lines`, the newest page (after `setAside`). */
  restart(lines: Line[]): void {
    const waiting = this.newer.peek() ?? [];
    this.toEnd = true;
    this.lines.value = lines;
    this.start = this.end = this.newer.value = null;
    if (waiting.length) this.add(waiting, false, 'latest');
    // (Those came with what is known of them.)
    for (const { msgid } of waiting) if (msgid) this.loose.take(msgid);
  }

  /** Drop what is older than `time`: messages after it are missing. */
  dropBefore(time: number): void {
    const lines = this.lines.peek();
    for (const line of lines) if (line.time < time) this.loose.keep(line);
    this.lines.value = lines.filter((l) => l.time >= time);
    this.start = null;
    this.historyDone.value = false;
  }

  /** Whether the message `msgid` is there (or waits to be shown). */
  holds(msgid: string): boolean {
    return [...this.lines.peek(), ...(this.newer.peek() ?? [])].some((l) => l.msgid === msgid);
  }

  /** A history request is out (`true`), answered (`false`) or failed, or
   * goes out once connected (`waiting`: no answer is due yet). */
  setLoading(state: boolean | 'failed' | 'waiting'): void {
    clearTimeout(this.historyTimer);
    if (state === true) this.historyTimer = setTimeout(() => this.setLoading('failed'), HISTORY_TIMEOUT_MS);
    batch(() => {
      this.loadingHistory.value = state === true || state === 'waiting';
      this.historyFailed.value = state === 'failed';
    });
  }

  update(key: string, fn: (line: Line) => Line): void {
    const change = (l: Line) => (l.msgid === key || l.key === key ? fn(l) : l);
    this.lines.value = this.lines.peek().map(change);
    const waiting = this.newer.peek();
    if (waiting?.some((l) => l.msgid === key)) this.newer.value = waiting.map(change);
  }

  /** Show a preview with its message, or keep it until that is loaded. */
  setPreview(target: string, preview: LinkPreview): void {
    if (this.holds(target)) {
      this.update(target, (l) => ({ ...l, preview }));
      return;
    }
    this.previews.set(target, preview);
    const oldest = this.previews.keys().next().value;
    if (this.previews.size > MAX_MEANWHILE && oldest !== undefined) this.previews.delete(oldest);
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
  /** What can be done about it. */
  action?: { label: string; run: () => void };
}

/** A page of history and what is known about it. */
interface HistoryPage {
  kind: HistoryRequest['kind'];
  lines: Line[];
  page: readonly Cursor[];
  gap: Gap | null;
  /** There may be more. */
  full: boolean;
  /** The server does not know where to go on from. */
  lost: boolean;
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
  /** Conversations opened while not connected: their history is asked for
   * after the welcome. */
  private readonly waitingHistory = new Set<Buffer>();
  /** Conversations read while not connected: the server is told then. */
  private readonly waitingMarks = new Set<Buffer>();
  /** Channel keys by folded name: those that worked, and those just tried. */
  private readonly keys = savedKeys();
  private readonly triedKeys = new Map<string, string>();
  /** Channels asked for on this connection and not answered yet: still ours
   * to join after a reload. */
  private readonly joining = new Map<string, string>();
  /** Channels that need another key than the one we have, to be asked for. */
  readonly keyWanted = signal<string[]>([]);
  /** The direct conversations to come back to (loaded with the welcome). */
  private queries: SavedQueries | null = null;
  /** Everything that happened in them before this connection is known. */
  private caughtUp = false;
  private pendingNames = new Map<string, Map<string, Member>>();
  private toastSeq = 0;
  readonly server: Buffer;
  /** Everyone's profiles (`draft/metadata-3`). */
  readonly profiles: Profiles;
  /** People the user does not want to hear from. */
  readonly ignored: IgnoreList;
  readonly presence: Presence;
  readonly encryption: Encryption;

  /** Reaction toggles sent but not answered yet, by buffer, message and
   * emoji: the state each one asked for, so a second click before the echo
   * takes the first one back instead of repeating it. */
  private readonly pendingReacts = new Map<string, { want: boolean; id: number; timer: ReturnType<typeof setTimeout> }>();
  /** The toggles sent and not yet echoed, per reaction, oldest first: an
   * echo answers the oldest (echoes come in the order the sends went). */
  private readonly sentReacts = new Map<string, { want: boolean; id: number }[]>();
  /** Until nothing said there waits any more (see `onceDecided`). */
  private readonly deciding = new WeakMap<Buffer, Promise<void>>();
  /** Closed channels until the server confirms that I left them: what still
   * comes from there, like the echo of my last message, does not open them
   * again. */
  private readonly parting = new Map<string, Buffer>();
  /** Channels to leave once what was written there has gone out. */
  private readonly leaving = new WeakMap<Buffer, object>();
  /** Reactions that wait until it is known whether they are encrypted. */
  private readonly waitingReacts = new Set<string>();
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

  readonly bots: Bots;
  /** The last thing the server said about the bots of a channel. */
  readonly botNews: Signal<BotNews | null> = signal(null);
  readonly work: Workflows;

  constructor(readonly client: IrcClient) {
    this.profiles = new Profiles(client);
    this.bots = new Bots(client, (name) => this.keptFromBots(name));
    this.work = new Workflows(client);
    this.ignored = new IgnoreList(client);
    this.presence = new Presence(client, () => this.buffers.peek());
    this.encryption = new Encryption(client, this);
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
    // A guest who gets an account keeps the conversations.
    effect(() => {
      const owner = this.owner(client.account.value);
      if (this.queries && client.state.value === 'connected' && this.queries.account !== owner) {
        this.queries = { ...this.queries, account: owner };
        this.saveQueries();
      }
    });
  }

  /** The connection closed: nothing asked on it is answered any more. */
  private connectionGone(): void {
    this.presence.reset();
    this.bots.reset();
    this.work.reset();
    this.joining.clear();
    this.caughtUp = false;
    for (const { buffer, id } of this.sending.values()) this.outgoingUnconfirmed(buffer, id);
    this.sending.clear();
    for (const buffer of this.buffers.peek()) {
      // (What waits for the next welcome is still to come.)
      if (buffer.loadingHistory.peek() && !this.waitingHistory.has(buffer)) buffer.setLoading(false);
      buffer.gap = null;
    }
  }

  private outgoingFailed(buffer: Buffer, id: number, reason: string, unconfirmed = false): void {
    // (Closed meanwhile: nobody sees it there.)
    if (!this.buffers.peek().includes(buffer) && buffer.outgoing.peek().some((o) => o.id === id)) this.toast(reason, 'error');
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
    this.say(buffer, message.text, message.replyTo, message.tags, () => false, message.action, message.sealed);
  }

  /** The server's answer to a message of ours: its echo, or a refusal. */
  private answered(msg: Message, label: string): boolean {
    const sent = this.sending.get(label);
    if (!sent) return false;
    this.sending.delete(label);
    const refused = isRefusal(msg);
    if (refused) {
      this.outgoingFailed(sent.buffer, sent.id, whyRefused(msg));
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
    // (`/msg #channel` is no direct conversation, and may be encrypted.)
    if (kind === 'query' && this.client.isChannel(name)) kind = 'channel';
    if (!buf) {
      buf = new Buffer(name, kind);
      this.byKey.set(key, buf);
      this.parting.delete(key);
      this.buffers.value = sortBuffers([...this.buffers.peek(), buf]);
      if (kind === 'query' && this.queries) {
        this.queries.closed.delete(key);
        this.saveQueries();
      }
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
    if (buf.kind === 'query' && this.queries) {
      // Closed until something new arrives, also for the next visit.
      const { closed } = this.queries;
      closed.delete(key);
      closed.set(key, Math.max(this.queries.seen, lastTime(buf)));
      for (const old of [...closed.keys()].slice(0, -MAX_CLOSED)) closed.delete(old);
      this.saveQueries();
    }
  }

  activeBuffer(): Buffer {
    return this.byKey.get(this.active.value) ?? this.server;
  }

  /** Show a notice for a moment; errors, and what one can act on, stay
   * longer (all can be closed). */
  toast(text: string, kind: Toast['kind'] = 'info', action?: Toast['action']): void {
    const id = ++this.toastSeq;
    this.toasts.value = [...this.toasts.peek(), { id, kind, text, ...(action ? { action } : {}) }].slice(-4);
    setTimeout(() => this.dismissToast(id), action ? 30_000 : kind === 'error' ? 12_000 : 6000);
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
    const target = this.wholeChannel(msg.params[0] ?? '*');
    const from = msg.source?.name ?? '*';
    if (this.client.isChannel(target)) return this.parting.get(this.key(target)) ?? this.buffer(target, 'channel');
    if (target.startsWith('$') || !msg.source?.user || target === '*') return this.server;
    return this.me(from) ? this.buffer(target, 'query') : this.buffer(from, 'query');
  }

  /** `#chan` for a message to its operators (`@#chan`) only. */
  wholeChannel(target: string): string {
    const prefixes = this.client.isupport.get('STATUSMSG') ?? '';
    const channel = target.slice(1);
    return target && prefixes.includes(target[0]!) && this.client.isChannel(channel) ? channel : target;
  }

  private messageLine(msg: Message): { buffer: Buffer; line: Line } | null {
    const line = this.lineOf(msg);
    // The history does not keep what was not for everybody.
    if (line && this.wholeChannel(msg.params[0] ?? '') !== msg.params[0]) delete line.msgid;
    if (!line) return null;
    const answered = this.answerOf(msg, line);
    return { buffer: answered ?? this.targetBuffer(msg), line };
  }

  /** The channel in which `line`, sent to me alone, answers a call of mine. */
  private answerOf(msg: Message, line: Line): Buffer | null {
    const place = this.bots.placeOf(line.replyTo);
    if (place === undefined || line.self) return null;
    const error = msg.tags[CALL_ERROR];
    if (error) line.text = callError(error, line.text);
    const buffer = this.besides(msg, place);
    if (buffer) line.whisper = true;
    return buffer;
  }

  /** The channel `place`, if `msg` tells me alone something from there. */
  private besides(msg: Message, place: string | undefined): Buffer | null {
    const buffer = place === undefined ? undefined : this.find(place);
    const here = buffer?.kind === 'channel' && this.me(msg.params[0]) && buffer.members.peek().has(this.client.fold(msg.source?.name ?? ''));
    return here ? buffer : null;
  }

  private lineOf(msg: Message): Line | null {
    const notice = msg.command === 'NOTICE';
    const sealed = msg.tags[MESSAGE_TAG];
    // (What the server put in its place is for other clients.)
    if (sealed) return { ...this.line(msg, notice ? 'notice' : 'privmsg', ''), crypt: { value: sealed, state: 'waiting' } };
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
    const shown = this.visible(buffer);
    buffer.add([line], !shown || Boolean(buffer.newer.peek()));
    // (Shown, but with the view further up in the history: not seen.)
    const seen = shown && !buffer.newer.peek();
    if (seen && !line.self) this.markRead(buffer);
    if (buffer.kind === 'query' && this.caughtUp && this.queries && line.time > this.queries.seen) {
      this.queries.seen = line.time;
      this.saveQueries();
    }
    if (!shown && !line.self && (line.highlight || buffer.kind === 'query') && isMessage(line.kind)) {
      try {
        this.onNotify?.(buffer, line);
      } catch (err) {
        console.error(err);
      }
    }
    // What one sends goes to the end of the conversation, and so does one.
    if (line.self && buffer.newer.peek() && isMessage(line.kind)) this.toLatest(buffer);
  }

  private handle(msg: Message): void {
    // A refused message says so itself, where it stands.
    if (msg.tags.label && this.answered(msg, msg.tags.label)) return;
    // Where one may not write, others are not told that one is writing: that
    // is no news, and answers nothing else that was sent there.
    if (msg.tags.label === TYPING_LABEL && isRefusal(msg)) return;
    if (HIDEABLE.has(msg.command) && this.ignored.has(msg.source?.name, msg.tags.account)) return;
    const handler = this.handlers.get(msg.command);
    if (handler) handler(msg, msg.params);
    // The answer to a question of the client's own is not for the log.
    else if (/^[0-9]{3}$/.test(msg.command) && !(asked(msg.tags.label) && (msg.command < '400' || /^96[0-5]$/.test(msg.command)))) this.numeric(msg);
  }

  /** What each command does to the chat; other numerics go to `numeric`. */
  private readonly handlers = new Map<string, (msg: Message, params: string[]) => void>([
    ['PRIVMSG', (msg) => this.spoken(msg)],
    ['NOTICE', (msg) => this.spoken(msg)],
    ['TAGMSG', (msg) => this.tagged(msg)],
    ['REDACT', (msg, [target = '', id = '']) => {
      const buffer = this.find(target) ?? this.find(msg.source?.name ?? '');
      buffer?.update(id, redacted);
      this.encryption.forget(id);
      // (It may still be on its way through the decryption.)
      void this.encryption.idle().then(() => buffer?.update(id, redacted));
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
    ['324', (msg, [, channel = '', ...modes]) => {
      const buffer = this.find(channel);
      // The answer to `/mode`.
      if (!asked(msg.tags.label)) this.info([channel, ...modes].join(' '), 'info', buffer ?? this.server);
      if (!buffer) return;
      buffer.modes.value = new Map();
      this.applyModes(buffer, modes);
    }],
    ['475', (msg, [, channel = '']) => this.wrongKey(msg, channel)],
    ['MODE', (msg, [target = '', ...modes]) => {
      const buffer = this.find(target);
      if (buffer?.kind !== 'channel') return;
      this.applyModes(buffer, modes);
      buffer.add([this.line(msg, 'mode', modes.join(' '))], false);
    }],
    // `MODE` with names. Those we do not know are shown as they are.
    ['PROP', (msg, [target = '', ...items]) => {
      const buffer = this.find(target);
      if (buffer?.kind !== 'channel') return;
      this.applyNamedModes(buffer, items);
      buffer.add([this.line(msg, 'mode', items.join(' '))], false);
    }],
    ['AWAY', (msg, params) => this.setMember(msg.source?.name ?? '', (m) => ({ ...m, away: params.length > 0 }))],
    ['ACCOUNT', (msg, [account = '*']) => this.setMember(msg.source?.name ?? '', ({ account: _old, ...m }) => (account === '*' ? m : { ...m, account }))],
    ['MARKREAD', (msg) => this.markedRead(msg)],
    ['RENAME', (msg) => this.channelRenamed(msg)],
    ['INVITE', (msg, [who = '', channel = '']) => this.invited(msg.source?.name ?? '', who, channel)],
    ['WALLOPS', (msg, params) => {
      const text = t('chat.wallops', { nick: msg.source?.name ?? '', text: params.at(-1) ?? '' });
      this.toast(text);
      this.info(text);
    }],
    ['WARN', (_msg, params) => {
      this.toast(params.at(-1) ?? '', 'error');
      this.info(params.at(-1) ?? '', 'error');
    }],
    ['NOTE', (msg, params) => this.noted(msg, params)],
    ['FAIL', (_msg, params) => this.failed(params)],
    ['ERROR', (_msg, [reason]) => this.info(reason ?? t('state.disconnected'), 'error')],
    ['001', (_msg, params) => {
      this.rejoin();
      this.restoreQueries();
      this.askWaiting();
      this.info(params.at(-1) ?? '');
    }],
    ['376', (msg) => this.greeted(msg)],
    ['422', (msg) => this.greeted(msg)],
  ]);

  /** The welcome is complete, and with it what the server supports. */
  private greeted(msg: Message): void {
    if (msg.command === '376') this.numeric(msg);
    // Announcements of the operators reach only those who want them (`+w`).
    this.client.send('MODE', [this.client.nick.peek(), '+w']);
    this.ignored.sync();
    void this.catchUp();
  }

  /** Somebody was invited to `channel`: me, or (`invite-notify`) another. */
  private invited(by: string, who: string, channel: string): void {
    if (!this.me(who)) {
      this.info(t('chat.invitedOther', { nick: by, who }), 'info', this.find(channel) ?? this.server);
      return;
    }
    const text = t('chat.invited', { nick: by, channel });
    this.toast(text, 'info', { label: t('chat.joinInvited', { channel }), run: () => this.join(channel) });
    this.info(text);
  }

  /** A note of the server, unless it answers something the client asked for
   * by itself (a token among them, which is nobody's to read). */
  private noted(msg: Message, params: string[]): void {
    if (asked(msg.tags.label) || (params[0] === 'ACCOUNT' && /TOKEN/.test(params[1] ?? ''))) return;
    const news = readBotNews(params);
    if (news) {
      this.botNews.value = news;
      this.info(news.text, 'info', this.find(news.channel) ?? this.server);
      return;
    }
    this.info(params.at(-1) ?? '');
  }

  /** A message or notice. */
  private spoken(msg: Message): void {
    this.worked(msg);
    const out = this.messageLine(msg);
    if (!out) return;
    out.buffer.setTyping(out.line.nick, false);
    if (out.line.crypt) void this.openLines(out.buffer, [out.line], true).then(([line = out.line]) => this.deliver(out.buffer, line));
    else this.deliver(out.buffer, out.line);
  }

  // ----- encrypted messages ---------------------------------------------------

  /** Decrypt `lines` of `buffer`; those that cannot be read say why. */
  private openLines(buffer: Buffer, lines: readonly Line[], live = false): Promise<Line[]> {
    return this.encryption.whileReading(buffer, this.openLinesNow(buffer, lines, live));
  }

  private async openLinesNow(buffer: Buffer, lines: readonly Line[], live: boolean): Promise<Line[]> {
    const wanted = lines.map(({ crypt, ...line }) => ({ ...line, value: crypt?.value ?? '' }));
    const opened = await this.encryption.open(buffer, wanted, live);
    this.noticeNewest(buffer, lines, opened);
    return lines.map((line, i) => this.withContent(line, opened[i]?.crypt, opened[i]?.content));
  }

  /** What was `opened` in `buffer` makes it an encrypted conversation, if it
   * belongs there. */
  private noticeNewest(buffer: Buffer, lines: readonly { nick: string; account?: string; time: number }[], opened: readonly { crypt: Crypt }[]): void {
    const newest = lines.findLast((_, i) => ['open', 'unknown'].includes(opened[i]?.crypt.state ?? ''));
    if (newest) this.encryption.noticed(buffer, newest);
  }

  private withContent(line: Line, crypt: Crypt | undefined, content: Content | undefined): Line {
    if (!crypt) return line;
    if (!content) return { ...line, crypt };
    const { text = '', reply } = content;
    const voice = decodeVoice(content.voice);
    return { ...line, crypt, text, kind: content.action ? 'action' : line.kind, highlight: !line.self && this.mentions(text), ...(reply ? { replyTo: reply } : {}), ...(voice ? { voice } : {}) };
  }

  /** The conversation `name`, also when it is not open: what is remembered
   * of its encryption counts then, too. */
  conversation(name: string): Buffer {
    return this.find(name) ?? new Buffer(name, this.client.isChannel(name) ? 'channel' : 'query');
  }

  /** `lines` of the conversation `name`, decrypted where they can be. */
  async readable(name: string, lines: readonly Line[]): Promise<Line[]> {
    if (!lines.some((l) => l.crypt)) return [...lines];
    const buffer = this.conversation(name);
    const sealed = await this.openLines(buffer, lines.filter((l) => l.crypt));
    return lines.map((l) => sealed.find((s) => s.key === l.key) ?? l);
  }

  /** The line of a message kept decrypted in this browser. */
  keptLine({ content, id = '', time, nick = '', account }: Kept): Line {
    const line: Line = { key: id, msgid: id, time, kind: 'privmsg', nick, account, text: '', self: this.me(nick), highlight: false, reactions: {}, redacted: false };
    return this.withContent(line, { value: '', state: 'open' }, content);
  }

  /** Decrypt what was loaded into `buffer`. */
  private async openLoaded(buffer: Buffer, lines: readonly Line[]): Promise<void> {
    if (!lines.length) return;
    const opened = new Map((await this.openLines(buffer, lines)).map((l) => [l.key, l]));
    batch(() => {
      const change = (l: Line): Line => {
        const now = opened.get(l.key);
        // (Reactions, and that it was deleted, may have come meanwhile.)
        return !now || l.redacted ? l : { ...now, reactions: l.reactions };
      };
      buffer.lines.value = buffer.lines.peek().map(change);
      if (buffer.newer.peek()) buffer.newer.value = buffer.newer.peek()!.map(change);
      this.dropConfirmed(buffer, [...opened.values()]);
      if (!buffer.newer.peek() && !this.visible(buffer)) this.recount(buffer);
    });
  }

  /** Encrypted reactions whose keys were not there. */
  private lockedReactions: { buffer: Buffer; msg: Message }[] = [];
  /** When a reaction was last set or taken back: they are read out of
   * order. */
  private readonly reactedAt = new Map<string, number>();

  /** Decrypt reactions to messages of `buffer`. */
  private openReactions(buffer: Buffer, messages: readonly Message[], live = false): Promise<void> {
    if (!messages.length) return Promise.resolve();
    return this.encryption.whileReading(buffer, this.openReactionsNow(buffer, messages, live));
  }

  private async openReactionsNow(buffer: Buffer, messages: readonly Message[], live: boolean): Promise<void> {
    const wanted = messages.map((m) => ({ value: m.tags[MESSAGE_TAG]!, nick: m.source?.name ?? '', time: parseTime(m.tags.time), ...(m.tags.msgid ? { msgid: m.tags.msgid } : {}), ...(m.tags.account ? { account: m.tags.account } : {}) }));
    const opened = await this.encryption.open(buffer, wanted, live);
    this.noticeNewest(buffer, wanted, opened);
    batch(() => {
      for (const [i, { crypt, content }] of opened.entries()) {
        const msg = messages[i]!;
        if (crypt.state === 'unknown') this.lockedReactions = [...this.lockedReactions.slice(-499), { buffer, msg }];
        if (!content?.reply || !(content.react || content.unreact)) continue;
        const key = [this.key(buffer.name.peek()), content.reply, content.react ?? content.unreact, this.client.fold(wanted[i]!.nick)].join('\0');
        if ((this.reactedAt.get(key) ?? 0) > wanted[i]!.time) continue;
        this.reactedAt.set(key, wanted[i]!.time);
        this.reaction(msg, buffer, content.reply, content.react, content.unreact);
      }
    });
  }

  /** Keys arrived (for these groups, or any): read what waited for them. */
  unlock(groups: readonly string[] | null): void {
    for (const buffer of this.buffers.peek()) {
      const locked = [...buffer.lines.peek(), ...(buffer.newer.peek() ?? [])].filter(({ crypt }) => crypt && crypt.state !== 'open' && (!groups || !crypt.group || groups.includes(crypt.group)));
      void this.openLoaded(buffer, locked);
    }
    const waiting = this.lockedReactions;
    this.lockedReactions = [];
    for (const { buffer, msg } of waiting) void this.openReactions(buffer, [msg]);
  }

  learnAccounts(buffer: Buffer): Promise<void> {
    return this.presence.ask(buffer);
  }

  learnModes(buffer: Buffer): Promise<boolean | 'outside'> {
    return loadModes(this, buffer, 'errors');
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
    if (!buffer || !pending) return;
    // Who was away is so until we hear otherwise.
    const before = buffer.members.peek();
    for (const [key, member] of pending) {
      const known = before.get(key);
      if (known) pending.set(key, { ...known, nick: member.nick, prefix: member.prefix });
    }
    buffer.members.value = pending;
    if (this.active.peek() === channel) this.look(buffer);
  }

  /** `buffer` is shown: ask for what is needed only then. */
  private look(buffer: Buffer): void {
    this.presence.look(buffer);
    this.encryption.look(buffer);
  }

  /** What is known about `nick` changes, in every channel. */
  private setMember(nick: string, change: (member: Member) => Member): void {
    const folded = this.client.fold(nick);
    for (const buffer of this.buffers.peek()) {
      const member = buffer.members.peek().get(folded);
      if (member) buffer.setMembers((m) => m.set(folded, change(member)));
    }
  }

  /** The account `nick` is logged in to, as far as it is known. */
  accountOf(nick: string): string | undefined {
    const folded = this.client.fold(nick);
    return this.buffers.peek().map((b) => b.members.peek().get(folded)?.account).find(Boolean);
  }

  private failed(p: string[]): void {
    // Call failures are reported by the call UI.
    if (isCallFailure(p)) return;
    // An unset profile key is an empty field, not an error: the
    // profile store clears it (see `Profiles`).
    if (p[0] === 'METADATA' && p[1] === 'KEY_NOT_SET') return;
    // The encryption says itself what it could not do.
    if (p[0] === 'KEYS') return;
    if (p[0] === 'CHANNEL' && p[1]?.startsWith('BOT_')) this.botNews.value = { channel: p[2] ?? '', text: '' };
    if (p[0] === 'CHATHISTORY') {
      for (const b of this.buffers.peek()) if (b.loadingHistory.peek() && p.some((x) => this.key(x) === this.key(b.name.peek()))) b.setLoading('failed');
    }
    this.toast(p.at(-1) ?? t('errors.generic'), 'error');
    this.info(`${p[0]} ${p[1]}: ${p.at(-1)}`, 'error');
  }

  /** A typing notice, a reaction, or the preview of a link. */
  private tagged(msg: Message): void {
    // Call signalling is the call manager's, never a conversation.
    if ('+ferrix.chat/call' in msg.tags || this.bots.heard(msg)) return;
    if (this.called(msg)) return;
    this.worked(msg);
    const found = previewOf(msg);
    if (found) this.targetBuffer(msg).setPreview(found.target, found.preview);
    if (!['+typing', '+draft/react', '+draft/unreact', MESSAGE_TAG].some((tag) => tag in msg.tags)) return;
    const buffer = this.targetBuffer(msg);
    if (msg.tags[MESSAGE_TAG]) {
      void this.openReactions(buffer, [msg], true);
      return;
    }
    const nick = msg.source?.name ?? '';
    const typing = msg.tags['+typing'];
    if (typing !== undefined && !this.me(nick)) buffer.setTyping(nick, typing === 'active');
    const react = msg.tags['+draft/react'];
    const unreact = msg.tags['+draft/unreact'];
    const target = replyTag(msg.tags);
    if ((react || unreact) && target) this.reaction(msg, buffer, target, react, unreact);
  }

  /** A bot says what it is doing. It stands under the message that started
   * it, or on a line of its own. */
  private worked(msg: Message): void {
    // (My own signals to a bot come back, too.)
    if (!('+draft/bot-tools' in msg.tags) || this.me(msg.source?.name)) return;
    const { trigger: started, place } = this.work.asideOf(msg);
    const aside = this.besides(msg, place ?? this.bots.placeOf(started));
    const buffer = aside ?? this.targetBuffer(msg);
    this.work.heard(msg, this.key(buffer.name.peek()), (trigger) => {
      const lines = [...buffer.lines.peek(), ...(buffer.newer.peek() ?? [])];
      if (trigger && lines.some((l) => l.msgid === trigger || l.call === trigger)) return trigger;
      const line = this.line(msg, 'action', t('steps.works'));
      delete line.msgid;
      line.highlight = false;
      line.work = line.key;
      this.deliver(buffer, line);
      return line.key;
    }, !!aside);
  }

  /** Somebody, maybe me, called a command of a bot: it reads like a message,
   * but the server does not keep it. */
  private called(msg: Message): boolean {
    const call = readCall(msg);
    if (!call) return false;
    const line = this.line(msg, 'privmsg', call.text);
    delete line.msgid;
    line.highlight = false;
    if (msg.tags.msgid) line.call = msg.tags.msgid;
    // (Called privately: the conversation with the bot is not opened for it.)
    const aside = line.self && call.channel && !this.client.isChannel(this.wholeChannel(msg.params[0] ?? '')) ? this.find(call.channel) : undefined;
    if (aside?.kind === 'channel') line.whisper = true;
    const buffer = aside?.kind === 'channel' ? aside : this.targetBuffer(msg);
    if (line.self) this.bots.called(line.call, buffer.name.peek());
    this.deliver(buffer, line);
    return true;
  }

  /** Why a bot is told nothing about the conversation `name`: it is
   * encrypted, which bots cannot read, or that is not known yet. */
  keptFromBots(name: string): string | null {
    const buffer = this.conversation(name);
    const how = this.encryption.decide(buffer);
    if (how === 'ask') void this.encryption.decided(buffer).catch(() => undefined);
    return how === 'plain' ? null : t(how === 'seal' ? 'bots.encrypted' : 'bots.notYet');
  }

  /** `buffer` as a place to call commands in. */
  placeOf(buffer: Buffer): Place {
    const { fold } = this.client;
    const name = buffer.name.peek();
    const channel = buffer.kind === 'channel';
    return { name, channel, has: (nick) => (channel ? buffer.members.peek().has(fold.call(this.client, nick)) : this.key(nick) === this.key(name)) };
  }

  /** The key we have for `channel` is wrong, or there is none yet. */
  private wrongKey(msg: Message, channel: string): void {
    const key = this.key(channel);
    this.triedKeys.delete(key);
    this.info(plainError(msg), 'error');
    // Kept, so the channel is still there after a reload.
    this.joining.set(key, channel);
    if (!this.keyWanted.peek().includes(channel)) this.keyWanted.value = [...this.keyWanted.peek(), channel];
  }

  /** The user gave a key for a channel that wants one, or gave up. */
  answerKey(channel: string, key: string | null): void {
    this.keyWanted.value = this.keyWanted.peek().filter((c) => c !== channel);
    if (key) {
      this.join(channel, key);
      return;
    }
    this.joining.delete(this.key(channel));
    this.keys.delete(this.key(channel));
    saveKeys(this.keys);
    this.saveChannels();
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
      this.presence.forget(channel);
      this.encryption.moved(buffer);
      // Whoever has a nick now need not be who had it before.
      buffer.setMembers((m) => {
        for (const [key, { account: _, ...member }] of m) m.set(key, { ...member, who: {} });
      });
      this.inChannel(channel);
      this.requestHistory(buffer);
      if (this.active.peek() === '*' || this.pendingFocus === this.key(channel)) {
        this.active.value = this.key(channel);
        if (this.pendingFocus !== null) this.opened.value++;
        this.pendingFocus = null;
      }
    } else {
      buffer.setMembers((m) => {
        const member: Member = { nick, prefix: '', away: false, who: {} };
        const account = p[1];
        if (account && account !== '*') member.account = account;
        m.set(this.client.fold(nick), member);
      });
      // A new membership: reactions seen before it are not this user's.
      this.joinSeen.set(`${this.key(channel)}\0${this.client.fold(nick)}`, this.reactSeq);
      this.bots.arrived(msg, channel);
      buffer.add([this.line(msg, 'join', '')], false);
    }
  }

  /** I am in `channel`: the key that opened it is the one to keep. */
  private inChannel(channel: string): void {
    const key = this.key(channel);
    const tried = this.triedKeys.get(key);
    this.triedKeys.delete(key);
    this.joining.delete(key);
    if (this.keyWanted.peek().some((c) => this.key(c) === key)) this.keyWanted.value = this.keyWanted.peek().filter((c) => this.key(c) !== key);
    if (tried && this.keys.get(key) !== tried) {
      this.keys.set(key, tried);
      saveKeys(this.keys);
    }
    this.saveChannels();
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
    this.bots.forget(nick);
    this.work.gone(nick);
  }

  /** Somebody changed their nick. */
  private renamed(msg: Message): void {
    const p = msg.params;
    const from = msg.source?.name ?? '';
    const to = p[0] ?? '';
    const folded = this.client.fold(from);
    this.ignored.renamed(from, to, msg.tags.account);
    this.bots.renamed(from, to);
    this.work.renamed(from, to);
    for (const buffer of this.buffers.peek()) {
      const member = buffer.members.peek().get(folded);
      if (member) {
        buffer.setMembers((m) => {
          m.delete(folded);
          m.set(this.client.fold(to), { ...member, nick: to });
        });
        buffer.add([this.line(msg, 'nick', to)], false);
      }
      this.renameReactions(buffer, member, from, to, parseTime(msg.tags.time));
    }
    const query = this.byKey.get(folded);
    if (query && query.kind === 'query') {
      this.byKey.delete(folded);
      this.byKey.set(this.client.fold(to), query);
      this.encryption.renamed(query, from, to);
      query.name.value = to;
      this.work.moved(folded, this.client.fold(to));
      this.saveQueries();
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
      pending.set(this.client.fold(nick), { nick, prefix: raw.slice(0, i), away: false, who: {} });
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
      this.encryption.renamed(buffer, p[0] ?? '', p[1] ?? '');
      buffer.name.value = p[1] ?? '';
      this.work.moved(oldKey, this.key(p[1] ?? ''));
      const key = this.keys.get(oldKey);
      if (key) {
        this.keys.delete(oldKey);
        this.keys.set(this.key(p[1] ?? ''), key);
        saveKeys(this.keys);
      }
      if (this.active.peek() === oldKey) this.active.value = this.key(p[1] ?? '');
      this.saveChannels();
    }
  }

  /** Somebody left a channel or was removed from it, maybe me. */
  private left(msg: Message): void {
    const [channel = '', ...more] = msg.params;
    if (this.me(msg.command === 'KICK' ? more[0] : msg.source?.name)) this.parting.delete(this.key(channel));
    const buffer = this.find(channel);
    if (!buffer) return;
    const by = msg.source?.name ?? '';
    const kicked = msg.command === 'KICK';
    const [gone = '', reason = ''] = kicked ? more : [by, ...more];
    const mine = this.me(gone);
    const away = mine ? [...buffer.members.peek().keys()] : [this.client.fold(gone)];
    buffer.setMembers((m) => away.forEach((nick) => m.delete(nick)));
    if (mine) {
      buffer.joined.value = false;
      this.encryption.moved(buffer);
      this.saveChannels();
      if (kicked) this.toast(t('chat.kickedYou', { nick: by, channel, reason: reason ? `: ${reason}` : '' }), 'error');
    }
    const line = this.line(msg, kicked ? 'kick' : 'part', reason);
    if (kicked) line.text = kickText(gone, reason);
    buffer.add([line], false);
    // Whoever is out of sight can hand on the nick without us knowing.
    const here = (nick: string): boolean => this.buffers.peek().some((b) => b.members.peek().has(nick));
    this.bots.keep(here);
    for (const nick of away) if (!here(nick)) this.work.gone(nick);
  }

  /** The reactions of a renamed user in one conversation follow the nick. */
  private renameReactions(buffer: Buffer, member: Member | undefined, from: string, to: string, time: number): void {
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
    if (member && !selfRename) this.moveMembership(bufferKey, folded, this.client.fold(to), joined);
    if (!theirs) return;
    if (buffer.request) {
      // (Those of `meanwhile` were all seen, those of the page were not.)
      buffer.meanwhile = buffer.meanwhile.map((r) => (this.client.fold(r.nick) === folded ? { ...r, nick: to } : r));
      if (joined === undefined && buffer.renames.push({ from: folded, to, time }) > MAX_MEANWHILE) buffer.renames.shift();
    }
    const lines = buffer.lines.peek();
    const renamed = lines.map((l) => this.renamedIn(l, bufferKey, folded, to, joined));
    if (renamed.some((l, i) => l !== lines[i])) buffer.lines.value = renamed;
  }

  /** The membership boundary moves with the member (whether or not they
   * reacted); a boundary left under the new nick by an earlier holder is not
   * theirs. A case-only rename keeps it. */
  private moveMembership(bufferKey: string, from: string, to: string, joined: number | undefined): void {
    if (from === to) return;
    this.joinSeen.delete(`${bufferKey}\0${from}`);
    if (joined !== undefined) this.joinSeen.set(`${bufferKey}\0${to}`, joined);
    else this.joinSeen.delete(`${bufferKey}\0${to}`);
  }

  /** `line` with the reactions of `from` (folded), as far as they were seen
   * after `joined`, now being those of `to`: the same line if there are none. */
  private renamedIn(line: Line, bufferKey: string, from: string, to: string, joined: number | undefined): Line {
    const keyOf = (emoji: string, nick: string) => `${bufferKey}\0${line.msgid ?? ''}\0${emoji}\0${nick}`;
    const seenAt = (emoji: string) => (line.msgid === undefined ? undefined : this.reactSeen.get(keyOf(emoji, from)));
    const ofThisMembership = (emoji: string) => joined === undefined || (seenAt(emoji) ?? -1) > joined;
    const has = (nicks: readonly string[], nick: string) => nicks.some((n) => this.client.fold(n) === nick);
    const all = Object.entries(line.reactions);
    if (!all.some(([emoji, nicks]) => ofThisMembership(emoji) && has(nicks, from))) return line;
    const reactions = all.map(([emoji, nicks]): [string, string[]] => {
      if (!ofThisMembership(emoji)) return [emoji, nicks];
      const seen = seenAt(emoji);
      if (seen !== undefined) {
        this.reactSeen.delete(keyOf(emoji, from));
        this.reactSeen.set(keyOf(emoji, this.client.fold(to)), seen);
      }
      const renamed = nicks.map((n) => (this.client.fold(n) === from ? to : n));
      return [emoji, renamed.filter((n, i) => !has(renamed.slice(0, i), this.client.fold(n)))];
    });
    return { ...line, reactions: Object.fromEntries(reactions) };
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
    if (react) this.noteReaction(bufferKey, target, react, nick);
    if (!buffer.loose.first(msg.tags.msgid)) return;
    const reaction = { target, emoji, nick, on: Boolean(react) };
    if (buffer.request && buffer.meanwhile.push(reaction) > MAX_MEANWHILE) buffer.meanwhile.shift();
    this.reacted(buffer, reaction);
  }

  /** Show a reaction with its message, or keep it until that is loaded. */
  private reacted(buffer: Buffer, reaction: Reaction): void {
    if (buffer.holds(reaction.target)) buffer.update(reaction.target, (l) => this.withChange(l, reaction));
    else buffer.loose.add(reaction);
  }

  private withChange(line: Line, { emoji, nick, on }: Reaction): Line {
    return (on ? withReaction : withoutReaction)(line, emoji, nick, (n) => this.client.fold(n));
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
    if (code >= 400 && code < 600) {
      // (A channel that will not have us is not asked for again.)
      if (JOIN_REFUSED.has(code) && this.joining.delete(this.key(msg.params[1] ?? ''))) this.saveChannels();
      this.toast(plainError(msg), 'error');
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

  /** Whether I am an operator of `buffer` (reactive). */
  operates(buffer: Buffer): boolean {
    const mine = buffer.members.value.get(this.client.fold(this.client.nick.value))?.prefix ?? '';
    return buffer.kind === 'channel' && buffer.joined.value && this.isOperator(mine);
  }

  /** Whether `prefix` is that of an operator, or a higher one. */
  isOperator(prefix: string): boolean {
    const [modes, chars] = this.memberModes();
    const operator = modes.indexOf('o');
    return [...prefix].some((c) => chars.includes(c) && chars.indexOf(c) <= operator);
  }

  /** The single changes in `+ab-c x y`. */
  private modeChanges([letters = '', ...args]: readonly string[]): { mode: string; adding: boolean; arg?: string; kind: 'member' | 'list' | 'channel' }[] {
    const [members] = this.memberModes();
    const [lists = '', always = '', setting = ''] = (this.client.isupport.get('CHANMODES') ?? 'beI,k,l,').split(',');
    let adding = true;
    return [...letters].flatMap((mode) => {
      if (mode === '+' || mode === '-') {
        adding = mode === '+';
        return [];
      }
      const kind = members.includes(mode) ? 'member' : lists.includes(mode) ? 'list' : 'channel';
      const takes = kind !== 'channel' || always.includes(mode) || (adding && setting.includes(mode));
      const arg = takes ? args.shift() : undefined;
      return [{ mode, adding, kind, ...(arg === undefined ? {} : { arg }) }];
    });
  }

  /** The modes of members, and the characters shown for them. */
  private memberModes(): [modes: string, chars: string] {
    const [modes = 'ov', chars = '@+'] = (this.client.isupport.get('PREFIX') ?? '(ov)@+').replace('(', '').split(')');
    return [modes, chars];
  }

  /** What a change of modes means for the members and the channel. */
  private applyModes(buffer: Buffer, args: string[]): void {
    const set = new Map(buffer.modes.peek());
    for (const { mode, adding, arg, kind } of this.modeChanges(args)) {
      if (kind === 'member') this.setPrefix(buffer, arg, mode, adding);
      if (kind !== 'channel') continue;
      if (adding) set.set(mode, arg ?? '');
      else set.delete(mode);
      if (mode === 'k') this.keyChanged(buffer, adding ? arg : undefined);
    }
    buffer.modes.value = set;
  }

  /** The member `nick` gets (or loses) the status `mode`. */
  private setPrefix(buffer: Buffer, nick: string | undefined, mode: string, on: boolean): void {
    const folded = this.client.fold(nick ?? '');
    const member = buffer.members.peek().get(folded);
    if (!member) return;
    const [modes, chars] = this.memberModes();
    const char = chars[modes.indexOf(mode)] ?? '';
    const prefix = on ? [...chars].filter((c) => c === char || member.prefix.includes(c)).join('') : member.prefix.replace(char, '');
    buffer.setMembers((m) => m.set(folded, { ...member, prefix }));
  }

  /** The same for `+name=value -name`. A mode that has no letter is kept
   * under its name. */
  private applyNamedModes(buffer: Buffer, items: string[]): void {
    let letters = '';
    const args: string[] = [];
    const others = new Map<string, string | null>();
    for (const item of items.flatMap((i) => i.split(' '))) {
      const [, sign, name, value] = /^([+-])([^=]+)(?:=(.*))?$/.exec(item) ?? [];
      if (!sign || !name) continue;
      const mode = this.client.modeNames.get(name);
      if (!mode?.letter) {
        // (Lists and the ranks of members are no settings of the channel.)
        if (mode?.type !== 1 && mode?.type !== 5) others.set(name, sign === '+' ? (value ?? '') : null);
      } else {
        letters += sign + mode.letter;
        if (value !== undefined) args.push(value);
      }
    }
    this.applyModes(buffer, [letters, ...args]);
    if (!others.size) return;
    const set = new Map(buffer.modes.peek());
    for (const [name, value] of others) {
      if (value === null) set.delete(name);
      else set.set(name, value);
    }
    buffer.modes.value = set;
  }

  /** The channel has another key, or none any more. */
  private keyChanged(buffer: Buffer, key: string | undefined): void {
    const name = this.key(buffer.name.peek());
    // (Some servers show `*` for it.)
    if (key === '*' || this.keys.get(name) === key) return;
    if (key) this.keys.set(name, key);
    else this.keys.delete(name);
    saveKeys(this.keys);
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

  /** What a page of history contains: its lines, and the reactions to them
   * and to others. With `restart`, it replaces what is loaded. */
  private readPage(buffer: Buffer, messages: readonly Message[], restart: boolean): Line[] {
    if (restart) buffer.setAside();
    const lines: Line[] = [];
    const reactions: Reaction[] = [];
    for (const m of messages) {
      if (this.ignored.has(m.source?.name, m.tags.account)) continue;
      const line = this.storedLine(m);
      if (line) lines.push(line);
      const found = previewOf(m);
      if (found) buffer.setPreview(found.target, found.preview);
      const reaction = m.command === 'TAGMSG' ? reactionOf(m) : null;
      if (!reaction || !buffer.loose.first(m.tags.msgid)) continue;
      const time = parseTime(m.tags.time);
      for (const r of buffer.renames) if (r.time >= time && r.from === this.client.fold(reaction.nick)) reaction.nick = r.to;
      reactions.push(reaction);
    }
    lines.forEach((line, i) => {
      const preview = line.msgid && buffer.previews.get(line.msgid);
      if (!preview) return;
      lines[i] = { ...line, preview };
      buffer.previews.delete(line.msgid!);
    });
    const loaded = new Map(lines.flatMap((l, i) => (l.msgid && (restart || !buffer.holds(l.msgid)) ? [[l.msgid, i] as const] : [])));
    const change = (at: number, reaction: Reaction) => (lines[at] = this.withChange(lines[at]!, reaction));
    // What was known of them before, then this page's, then what newer
    // pages (or live messages) said.
    const known = [...loaded].flatMap(([msgid, at]) => {
      const loose = buffer.loose.take(msgid);
      if (loose) lines[at] = { ...lines[at]!, reactions: loose.reactions };
      return loose ? [[at, loose.later] as const] : [];
    });
    const apply = (reaction: Reaction) => {
      const at = loaded.get(reaction.target);
      if (at === undefined) this.reacted(buffer, reaction);
      else change(at, reaction);
    };
    reactions.forEach(apply);
    for (const [at, later] of known) for (const reaction of later) change(at, reaction);
    buffer.renames = [];
    // (Only what the page changed: the rest is there already.)
    const id = (r: Reaction) => JSON.stringify([r.target, r.emoji, this.client.fold(r.nick)]);
    const touched = new Set(reactions.map(id));
    for (const reaction of buffer.meanwhile.splice(0)) if (touched.has(id(reaction))) apply(reaction);
    return lines;
  }

  /** The line of a stored message or event. */
  private storedLine(m: Message): Line | null {
    const [first = '', second = '', third = ''] = m.params;
    const event = (kind: LineKind, text: string) => (this.me(m.source?.name) && kind !== 'topic' && kind !== 'mode' && kind !== 'nick' && kind !== 'kick' ? null : this.line(m, kind, text));
    switch (m.command) {
      case 'PRIVMSG':
      case 'NOTICE':
        return this.lineOf(m);
      case 'JOIN':
        return event('join', '');
      case 'PART':
        return event('part', second);
      case 'QUIT':
        return event('quit', first);
      case 'NICK':
        return event('nick', first);
      case 'KICK':
        return event('kick', kickText(second, third));
      case 'TOPIC':
        return event('topic', second);
      case 'MODE':
      case 'PROP':
        return event('mode', m.params.slice(1).join(' '));
      default:
        return null;
    }
  }

  private handleBatch(b: Batch): void {
    if (b.type === BOT_CMDS) {
      if (!this.ignored.has(b.messages[0]?.source?.name, b.messages[0]?.tags.account)) this.bots.heardBatch(b.messages);
      return;
    }
    if (b.type !== 'chathistory') {
      // (The label of an answer in several lines is the batch's.)
      const { label } = b.tags;
      for (const m of b.messages) this.handle(label && !m.tags.label ? { ...m, tags: { ...m.tags, label } } : m);
      return;
    }
    this.historyPage(b);
  }

  /** A page of history that was asked for. */
  private historyPage(b: Batch): void {
    const target = b.params[0] ?? '';
    const buffer = this.find(target) ?? this.buffer(target, this.client.isChannel(target) ? 'channel' : 'query');
    const page = b.messages.filter((m) => !(HISTORY_CONTEXT in m.tags)).map(cursorOf);
    const ended = HISTORY_END in b.tags;
    const { gap } = buffer;
    const { kind, from } = buffer.request ?? { kind: 'before' as const, from: null };
    buffer.gap = null;
    buffer.request = null;
    const known = new Set(buffer.lines.peek().map((l) => l.msgid));
    // (More messages of the page's last millisecond may be on the next one.)
    const until = kind === 'latest' && from ? from.time : (page.at(-1)?.time ?? 0) - 1;
    batch(() => {
      for (const id of deletedIn(buffer.lines.peek(), page, until)) {
        buffer.update(id, redacted);
        this.encryption.forget(id);
      }
      const lines = this.readPage(buffer, b.messages, kind === 'restart');
      this.placePage(buffer, { kind, lines, page, gap, full: page.length >= HISTORY_PAGE && !ended, lost: kind === 'after' && !page.length && !ended });
      if (buffer.latestNext && !buffer.request) this.toLatest(buffer);
      this.dropConfirmed(buffer, lines.filter((l) => !l.crypt && (!l.msgid || !known.has(l.msgid))));
      if (!buffer.request) buffer.setLoading(false);
      if (!buffer.newer.peek() && !this.visible(buffer)) this.recount(buffer);
    });
    this.openPage(buffer, b.messages, page[0]?.time, until);
    // Shown already, the missed messages of a reconnect included.
    if (this.visible(buffer) && !buffer.gap) this.markRead(buffer);
  }

  /** Decrypt what a page of history, from `from` to `until`, has brought. */
  private openPage(buffer: Buffer, messages: Message[], from: number | undefined, until: number): void {
    const sealed = new Set(messages.flatMap((m) => (m.tags[MESSAGE_TAG] && m.tags.msgid ? [m.tags.msgid] : [])));
    if (!sealed.size) return;
    // (What this page showed is not all that is kept decrypted.)
    if (from !== undefined) this.encryption.forgetOthers(buffer, new Set(messages.flatMap((m) => m.tags.msgid ?? [])), from, until);
    void this.openLoaded(buffer, [...buffer.lines.peek(), ...(buffer.newer.peek() ?? [])].filter((l) => l.crypt?.state === 'waiting' && sealed.has(l.msgid ?? '')));
    void this.openReactions(buffer, messages.filter((m) => m.command === 'TAGMSG' && m.tags[MESSAGE_TAG] && !this.ignored.has(m.source?.name, m.tags.account)));
  }

  /** Put a page of history where it belongs, and ask for the next one if
   * messages are still missing in between. */
  private placePage(buffer: Buffer, placed: HistoryPage): void {
    const { kind, lines, page, full, lost } = placed;
    if (kind === 'restart') {
      buffer.restart(lines);
      buffer.start = page[0] ?? null;
      buffer.historyDone.value = !full;
    } else if (kind !== 'after') {
      this.placeOlder(buffer, placed);
    } else if (lost) {
      // The server no longer knows the message to go on from.
      this.toLatest(buffer);
    } else {
      buffer.add(lines, false, 'latest');
      buffer.end = page.at(-1) ?? buffer.end;
      if (!full) buffer.attach();
    }
  }

  /** After a reconnect: everything missed, not only the newest page. */
  private placeOlder(buffer: Buffer, { kind, lines, page, gap, full }: HistoryPage): void {
    const [oldest] = page;
    const older = kind === 'before' && !gap;
    buffer.add(lines, false, kind === 'latest' ? 'latest' : 'before', older ? 'oldest' : 'newest');
    if (older) buffer.start = oldest ?? buffer.start;
    if (!gap) {
      if (!full) buffer.historyDone.value = true;
    } else if (full && oldest && leavesOpen(gap, page)) {
      if (gap.pages > 0) this.askHistory(buffer, { kind: 'before', from: oldest, gap: { ...gap, pages: gap.pages - 1 } });
      // Too much was missed: go on from here, without a hole.
      else buffer.dropBefore(oldest.time);
    }
  }

  /** Count what is unread from the lines that are there. */
  private recount(buffer: Buffer): void {
    const marker = buffer.readMarker.peek();
    const unread = buffer.lines.peek().filter((l) => !l.self && isMessage(l.kind) && l.time > marker);
    buffer.unread.value = unread.length;
    buffer.highlights.value = unread.filter((l) => l.highlight).length;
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

  /** Connected: ask for what was opened before, and tell what was read. */
  private askWaiting(): void {
    const open = new Set(this.buffers.peek());
    const history = [...this.waitingHistory].filter((b) => open.has(b));
    const marks = [...this.waitingMarks].filter((b) => open.has(b));
    this.waitingHistory.clear();
    this.waitingMarks.clear();
    for (const buffer of history) {
      buffer.setLoading(false);
      this.requestHistory(buffer);
    }
    for (const buffer of marks) this.sendMarker(buffer);
  }

  /** Ask for the latest history (and the read marker) of a buffer. */
  requestHistory(buffer: Buffer): void {
    if (!this.client.ready) {
      // Too early (the chat shows while it still connects). What the server
      // supports is not known yet either.
      this.waitingHistory.add(buffer);
      buffer.setLoading('waiting');
      return;
    }
    const name = buffer.name.peek();
    if (this.client.has('draft/read-marker')) this.client.send('MARKREAD', [name]);
    if (!this.client.has('draft/chathistory')) return;
    if (buffer.newer.peek()) {
      // Further up in the history: what was missed is loaded on the way
      // down, unless nobody is reading there.
      if (!this.visible(buffer)) this.toLatest(buffer);
      return;
    }
    const newest = buffer.lines.peek().findLast((l) => isMessage(l.kind));
    // A gap that was still being closed stays one.
    const before = buffer.request?.gap;
    const gap = newest && { until: newest.time, msgid: newest.msgid, pages: GAP_PAGES };
    this.askHistory(buffer, {
      kind: 'latest',
      from: newest ? cursorAt(newest) : null,
      gap: gap && before && before.until <= gap.until ? { ...before, pages: GAP_PAGES } : (gap ?? null),
    });
  }

  private askHistory(buffer: Buffer, request: HistoryRequest): void {
    const { kind, from, gap } = request;
    buffer.gap = gap;
    buffer.request = request;
    buffer.meanwhile = [];
    buffer.renames = [];
    buffer.setLoading(true);
    const [sub, at] = kind === 'before' || kind === 'after' ? [kind.toUpperCase(), from ? selector(from) : '*'] : ['LATEST', '*'];
    // Not sent: there will be no answer to wait for.
    if (!this.client.send('CHATHISTORY', [sub, buffer.name.peek(), at, String(HISTORY_PAGE)])) buffer.setLoading('failed');
  }

  /** Whether history can be asked for now; repeats what failed instead. */
  private mayLoad(buffer: Buffer): boolean {
    if (!this.client.has('draft/chathistory') || buffer.loadingHistory.peek()) return false;
    if (!buffer.historyFailed.peek() || !buffer.request) return true;
    this.askHistory(buffer, buffer.request);
    return false;
  }

  /** Load the page before the oldest line we have, or what failed to load. */
  loadOlder(buffer: Buffer): void {
    if (!this.mayLoad(buffer) || buffer.historyDone.peek()) return;
    const lines = buffer.lines.peek();
    const oldest = lines.find((l) => l.msgid) ?? lines.find((l) => isMessage(l.kind));
    const from = buffer.start ?? (oldest ? cursorAt(oldest) : null);
    this.askHistory(buffer, { kind: from ? 'before' : 'latest', from, gap: null });
  }

  /** Load the page after the newest line we have, when that is not the
   * newest there is. */
  loadNewer(buffer: Buffer): void {
    if (!buffer.newer.peek() || !this.mayLoad(buffer)) return;
    const newest = buffer.lines.peek().findLast((l) => l.msgid);
    const from = buffer.end ?? (newest ? cursorAt(newest) : null);
    if (from) this.askHistory(buffer, { kind: 'after', from, gap: null });
    else this.toLatest(buffer);
  }

  /** Leave the place in the history for the newest messages. */
  toLatest(buffer: Buffer): void {
    // An answer does not say what it answers: the page that is still coming
    // would be taken for the newest one.
    buffer.latestNext = !!buffer.request && buffer.loadingHistory.peek();
    if (!buffer.latestNext && this.client.has('draft/chathistory')) this.askHistory(buffer, { kind: 'restart', from: null, gap: null });
  }

  markRead(buffer: Buffer): void {
    // (The newest messages are not even loaded.)
    if (buffer.newer.peek()) return;
    const last = buffer.lines.peek().findLast((l) => isMessage(l.kind));
    // Nothing to read yet, and what comes with the connection may never be
    // looked at: it is read when it is shown.
    if (!last && !this.client.ready) return;
    const time = last?.time ?? Date.now();
    const had = buffer.unread.peek() > 0 || time > buffer.readMarker.peek();
    buffer.markRead(time);
    if (!had || buffer.kind === 'server') return;
    if (this.client.ready) this.sendMarker(buffer);
    else this.waitingMarks.add(buffer);
  }

  /** Tell the server (and with it my other devices) what is read. */
  private sendMarker(buffer: Buffer): void {
    if (this.client.has('draft/read-marker')) this.client.send('MARKREAD', [buffer.name.peek(), `timestamp=${formatTime(buffer.readMarker.peek())}`]);
  }

  select(key: string): void {
    this.active.value = key;
    const buffer = this.byKey.get(key);
    if (!buffer) return;
    // Restored from the last visit: its messages are loaded when needed.
    if (buffer.kind === 'query' && !buffer.lines.peek().length && !buffer.historyDone.peek() && !buffer.loadingHistory.peek()) this.requestHistory(buffer);
    this.markRead(buffer);
    this.leaving.delete(buffer);
    this.look(buffer);
  }

  join(channel: string, key?: string): void {
    this.pendingFocus = this.key(channel);
    const here = this.find(channel);
    if (here) this.leaving.delete(here);
    if (key) this.triedKeys.set(this.key(channel), key);
    // Too early (the chat shows while it still connects): not lost.
    if (['connecting', 'registering'].includes(this.client.state.peek()) || !this.client.send('JOIN', key ? [channel, key] : [channel])) this.waitingJoins.set(channel, key);
  }

  /** Leave a channel, or close a conversation. What was written in a channel
   * goes out before: it may still wait to be encrypted, or for whether it is.
   * Whoever comes back or writes meanwhile stays. */
  part(buffer: Buffer, reason = ''): void {
    if (this.leaving.has(buffer)) return;
    if (buffer.kind !== 'channel' || !buffer.joined.peek() || (!this.deciding.has(buffer) && !this.sealing(buffer))) {
      this.leave(buffer, reason);
      return;
    }
    const mine = {};
    this.leaving.set(buffer, mine);
    let timer: ReturnType<typeof setTimeout> | undefined;
    const late = new Promise<boolean>((resolve) => (timer = setTimeout(resolve, LEAVE_MS, true)));
    void Promise.race([this.allOut(buffer), late]).then((gaveUp) => {
      clearTimeout(timer);
      if (this.leaving.get(buffer) !== mine) return;
      this.leaving.delete(buffer);
      // Nobody sees there any more what could not be sent. (What is being
      // encrypted may still go out: see `outgoingFailed`.)
      const failed = buffer.outgoing.peek().find((o) => o.state === 'failed');
      const undecided = gaveUp ? buffer.outgoing.peek().filter((o) => o.state === 'sending' && !o.sealed && !o.missing.length) : [];
      for (const { id } of undecided) this.discard(buffer, id);
      if (failed || undecided.length) this.toast(failed?.reason ?? t('crypt.undecided'), 'error');
      this.leave(buffer, reason);
    });
  }

  /** Whether a message or reaction may still be on its way to be encrypted. */
  private sealing(buffer: Buffer): boolean {
    const reactions = `${this.key(buffer.name.peek())}\0`;
    return buffer.outgoing.peek().some((o) => o.sealed && o.state === 'sending') || (this.encryption.encrypts(buffer) && [...this.pendingReacts.keys()].some((key) => key.startsWith(reactions)));
  }

  /** Once nothing for `buffer` waits any more before it goes out. */
  private async allOut(buffer: Buffer): Promise<false> {
    while (this.deciding.has(buffer)) await this.deciding.get(buffer);
    await this.encryption.idle();
    return false;
  }

  private leave(buffer: Buffer, reason: string): void {
    if (buffer.kind === 'channel' && buffer.joined.peek()) {
      const sent = this.client.send('PART', reason ? [buffer.name.peek(), reason] : [buffer.name.peek()]);
      if (sent) this.parting.set(this.key(buffer.name.peek()), buffer);
    }
    this.remove(buffer.name.peek());
    this.joining.delete(this.key(buffer.name.peek()));
    this.saveChannels();
  }

  openQuery(nick: string): void {
    this.leaving.delete(this.buffer(nick, 'query'));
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
   *
   * It also stays there if the server does not say whether the conversation
   * is encrypted. In an encrypted conversation (or `sealed`: it was one when
   * the message was written) it goes out encrypted, or not at all.
   */
  say(buffer: Buffer, text: string, replyTo?: string, extraTags: Record<string, string> = {}, unsent?: () => boolean | void, action = isAction(text), sealed = false): void {
    this.leaving.delete(buffer);
    this.utter(buffer, text, replyTo, extraTags, unsent, action, sealed);
  }

  private utter(buffer: Buffer, text: string, replyTo: string | undefined, extraTags: Record<string, string>, unsent: (() => boolean | void) | undefined, action: boolean, sealed: boolean, resumed = false): void {
    const how = sealed ? 'seal' : this.encryption.decide(buffer);
    const message: Outgoing = { id: ++this.nextOutgoing, text, time: Date.now(), tags: extraTags, action, state: 'sending', reason: '', unconfirmed: false, missing: [], ...(replyTo ? { replyTo } : {}), ...(how === 'seal' ? { sealed: true } : {}) };
    if (this.mustWait(buffer, how, resumed)) {
      // Shown as on its way meanwhile; the user may take it back.
      const { id } = message;
      const waits = () => buffer.outgoing.peek().some((o) => o.id === id);
      buffer.outgoing.value = [...buffer.outgoing.peek(), message];
      const goOn = () => {
        if (!waits()) return;
        // (Nothing more is learnt about a channel that was closed.)
        if (buffer.kind === 'channel' && !this.buffers.peek().includes(buffer) && this.encryption.decide(buffer) !== 'seal') {
          this.outgoingFailed(buffer, id, t('crypt.undecided'));
          return;
        }
        this.discard(buffer, id);
        const last = this.nextOutgoing;
        try {
          // (Written as an encrypted message, it stays one.)
          this.utter(buffer, text, replyTo, extraTags, unsent, action, sealed || how === 'seal', true);
        } catch (err) {
          buffer.outgoing.value = [...buffer.outgoing.peek().filter((o) => o.id <= last), message];
          this.outgoingFailed(buffer, id, (err as Error).message);
        }
      };
      this.onceDecided(buffer, goOn, (err) => {
        if (this.client.state.peek() === 'connected') this.outgoingFailed(buffer, id, err.message);
        else if (waits()) this.notSent(buffer, message, unsent);
      });
      return;
    }
    const seal = how === 'seal';
    const target = buffer.name.peek();
    const { id } = message;
    const tracked = seal || (this.client.has('echo-message') && this.client.has('labeled-response'));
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
      this.notSent(buffer, { ...message, missing: parts }, unsent);
    };
    // The wait for the answer starts when the last line has gone out, not
    // while it waits for the send bucket.
    let timer: ReturnType<typeof setTimeout> | undefined;
    const sent = (complete: boolean) => {
      partly ||= complete;
      clearTimeout(timer);
      if (tracked && !lost) timer = setTimeout(() => this.outgoingUnconfirmed(buffer, id), SEND_TIMEOUT_MS);
    };
    if (seal) {
      this.saySealed(buffer, message, action ? text.slice(4) : text, (value, target, label, piece) => {
        // (Given up, or taken back, while it was encrypted.)
        if (lost || !buffer.outgoing.peek().some((o) => o.id === id)) return false;
        this.sending.set(label, { buffer, id, text: piece });
        if (!this.client.send('PRIVMSG', [target, FALLBACK_TEXT], { [MESSAGE_TAG]: value, label }, { dropped, sent: () => sent(true) })) dropped();
        return !lost;
      }, parts);
      return;
    }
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
    if (this.typingIn === buffer) this.sendTyping(buffer, 'done');
    this.typingIn = null;
    if (!this.client.has('echo-message')) this.deliver(buffer, this.ownLine(text, action, replyTo, decodeVoice(extraTags[VOICE_TAG])));
  }

  /** Nothing of `message` could go out: `unsent` takes it back, or it stays. */
  private notSent(buffer: Buffer, message: Outgoing, unsent?: () => boolean | void): void {
    this.discard(buffer, message.id);
    if (unsent?.() === false) buffer.outgoing.value = [...buffer.outgoing.peek(), { ...message, state: 'failed', reason: t('chat.notSent') }];
  }

  /** Encrypt `message` piece by piece, and `send` each. */
  private saySealed(buffer: Buffer, message: Outgoing, text: string, send: (value: string, target: string, label: string, piece: string) => boolean, parts: string[]): void {
    parts.push(...cutText(text.replace(/\r/g, '')));
    const { id, replyTo, tags, action } = message;
    const voice = tags[VOICE_TAG];
    buffer.outgoing.value = buffer.outgoing.peek().map((o) => (o.id === id ? { ...o, missing: [...parts] } : o));
    const contents = parts.map((part) => ({ text: part, ...(action ? { action } : {}), ...(replyTo ? { reply: replyTo } : {}), ...(voice ? { voice } : {}) }));
    const pieces = [...parts];
    this.encryption
      .seal(buffer, contents, (value, target, i) => send(value, target, `m${id}.${i + 1}`, pieces[i]!))
      .catch((err: Error) => this.outgoingFailed(buffer, id, err.message));
    if (this.typingIn === buffer) this.sendTyping(buffer, 'done');
    this.typingIn = null;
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

  /** Whether `line` shows a reaction of mine: by my nick (an ordinary echo), or
   * acknowledged as mine. That only stands in for one that names no one (an
   * anonymous channel's). */
  private reactedByMe(line: Line, emoji: string, key: string): boolean {
    const nicks = Object.hasOwn(line.reactions, emoji) ? (line.reactions[emoji] ?? []) : [];
    const has = (nick: string) => nicks.some((n) => this.client.fold(n) === nick);
    return has(this.client.fold(this.client.nick.peek())) || (has('anonymous') && this.ownReacts.has(key));
  }

  /** A reaction whose echo is to come. */
  private noteSent(key: string, reaction: { want: boolean; id: number }): void {
    const sent = this.sentReacts.get(key) ?? [];
    // Bounded: echoes that never came (a refusal) are not kept forever.
    sent.push(reaction);
    if (sent.length > 16) sent.shift();
    this.sentReacts.set(key, sent);
  }

  /** React with `emoji`, or take my reaction back when I already gave it. */
  react(buffer: Buffer, msgid: string, emoji: string, resumed = false, sealed = false): void {
    const key = `${this.key(buffer.name.peek())}\0${msgid}\0${emoji}`;
    const how = sealed ? 'seal' : this.encryption.decide(buffer);
    if (this.mustWait(buffer, how, resumed)) {
      this.reactOnceDecided(buffer, msgid, emoji, key, how === 'seal');
      return;
    }
    const me = this.client.nick.peek();
    const line = buffer.lines.peek().find((l) => l.msgid === msgid);
    const shown = !!line && this.reactedByMe(line, emoji, key);
    // A toggle whose result shows already was answered.
    if (this.pendingReacts.get(key)?.want === shown) this.clearPendingReact(key);
    const mine = this.pendingReacts.get(key)?.want ?? shown;
    const tag = mine ? '+draft/unreact' : '+draft/react';
    const params = [buffer.name.peek()];
    const tags = { [tag]: emoji, ...replyTags(msgid) };
    const seal = how === 'seal';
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
    /** Send the reaction; encrypted, that takes a moment. */
    const send = (): boolean => {
      if (!seal) return this.client.send('TAGMSG', params, tags);
      const content = { reply: msgid, ...(mine ? { unreact: emoji } : { react: emoji }) };
      this.encryption
        .seal(buffer, [content], (value, target) => this.client.send('TAGMSG', [target], { [MESSAGE_TAG]: value, '+draft/persist': '' }))
        .catch((err: Error) => {
          settle();
          this.toast(err.message, 'error');
        });
      return true;
    };
    if (seal || this.client.has('echo-message')) {
      // The echo shows the change once the server has taken it.
      if (send()) {
        expect();
        this.noteSent(key, { want: !mine, id });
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

  /** Whether what goes to `buffer` has to wait (see `onceDecided`). `resumed`:
   * it did, and it is its turn. */
  private mustWait(buffer: Buffer, how: ReturnType<Encryption['decide']>, resumed: boolean): boolean {
    return how === 'ask' || (!resumed && this.deciding.has(buffer));
  }

  /** Do `go` once it is known whether `buffer` is encrypted, or `fail` if that
   * cannot be found out: one after the other, in the order of the calls. */
  private onceDecided(buffer: Buffer, go: () => void, fail: (err: Error) => void): void {
    const asked = this.encryption.decided(buffer);
    asked.catch(() => undefined);
    const before = this.deciding.get(buffer) ?? Promise.resolve();
    // (Something new may have come up while those before it had their turn.)
    const done = before.then(() => asked).then(() => this.encryption.decided(buffer)).then(go).catch(fail);
    this.deciding.set(buffer, done);
    void done.finally(() => {
      if (this.deciding.get(buffer) === done) this.deciding.delete(buffer);
    });
  }

  /** Nothing shows yet that a click was heard: another one does not take the
   * reaction back. */
  private reactOnceDecided(buffer: Buffer, msgid: string, emoji: string, key: string, sealed: boolean): void {
    if (this.waitingReacts.has(key)) return;
    this.waitingReacts.add(key);
    const go = () => {
      this.waitingReacts.delete(key);
      if (this.buffers.peek().includes(buffer)) this.react(buffer, msgid, emoji, true, sealed);
    };
    this.onceDecided(buffer, go, (err) => {
      this.waitingReacts.delete(key);
      this.toast(this.client.state.peek() === 'connected' ? err.message : t('chat.notSent'), 'error');
    });
  }

  redact(buffer: Buffer, msgid: string): void {
    this.client.send('REDACT', [buffer.name.peek(), msgid]);
  }

  private lastTyping = 0;
  /** Where others have been told that I am typing. */
  private typingIn: Buffer | null = null;
  /** The user is writing `text`: tell the others, unless that is switched
   * off, or the text is a command and not for them. */
  typing(buffer: Buffer, text: string): void {
    if (!sendTyping.peek() || !text || text.startsWith('/')) return;
    if (!this.client.has('message-tags') || buffer.kind === 'server') return;
    const now = Date.now();
    if (this.typingIn === buffer && now - this.lastTyping < 3000) return;
    this.lastTyping = now;
    this.typingIn = buffer;
    this.sendTyping(buffer, 'active');
  }

  /** (With a label, as nobody asked for it: see `handle`.) */
  private sendTyping(buffer: Buffer, state: 'active' | 'done'): void {
    this.client.send('TAGMSG', [buffer.name.peek()], { '+typing': state, ...(this.client.has('labeled-response') ? { label: TYPING_LABEL } : {}) });
  }

  /** Hide `nick` (`hide`), or hear from them again. */
  ignore(nick: string, account = this.accountOf(nick), hide = true): void {
    if (hide) this.ignored.add(nick, account);
    else this.ignored.remove(nick, account);
    for (const buffer of this.buffers.peek()) {
      if (buffer.kind === 'server') continue;
      if (hide) this.dropIgnored(buffer);
      // What was left out before is only on the server.
      else if (buffer.lines.peek().length) this.toLatest(buffer);
    }
  }

  /** Take what ignored people wrote out of a conversation. */
  private dropIgnored(buffer: Buffer): void {
    const hidden = (nick: string) => this.ignored.has(nick);
    const without = (l: Line): Line[] => {
      if (isMessage(l.kind) && this.ignored.has(l.nick, l.account)) return [];
      if (!Object.values(l.reactions).some((who) => who.some(hidden))) return [l];
      const reactions = Object.entries(l.reactions).map(([emoji, who]) => [emoji, who.filter((n) => !hidden(n))] as const);
      return [{ ...l, reactions: Object.fromEntries(reactions.filter(([, who]) => who.length)) }];
    };
    batch(() => {
      buffer.lines.value = buffer.lines.peek().flatMap(without);
      const waiting = buffer.newer.peek();
      if (waiting) buffer.newer.value = waiting.flatMap(without);
      for (const nick of buffer.typing.peek()) if (hidden(nick)) buffer.setTyping(nick, false);
      if (!this.visible(buffer) && !buffer.newer.peek()) this.recount(buffer);
    });
  }

  // ----- coming back to where one was --------------------------------------

  private saveChannels(): void {
    saveChannels([...new Set([...this.joinedChannels(), ...this.joining.values()])]);
  }

  private rejoin(): void {
    const channels = [...new Set([...this.joinedChannels(), ...savedChannels()])];
    const keyOf = (channel: string) => this.keys.get(this.key(channel));
    // Keys are matched to channels by their place, so those come first.
    channels.sort((a, b) => Number(!keyOf(a)) - Number(!keyOf(b)));
    // Comma-separated JOINs: one line per ~400 bytes instead of one per
    // channel, so reconnecting with many channels is not slowed by pacing.
    const utf8 = new TextEncoder();
    const paramsFor = (some: readonly string[]) => {
      const keys = some.map(keyOf).filter(Boolean);
      return [some.join(','), ...(keys.length ? [keys.join(',')] : [])];
    };
    let some: string[] = [];
    for (const channel of channels) {
      this.joining.set(this.key(channel), channel);
      // Bytes, not characters: channel names may be non-ASCII.
      if (some.length && utf8.encode(`JOIN ${paramsFor([...some, channel]).join(' ')}`).length > 400) {
        this.client.send('JOIN', paramsFor(some));
        some = [];
      }
      some.push(channel);
    }
    if (some.length) this.client.send('JOIN', paramsFor(some));
    for (const [channel, key] of this.waitingJoins) this.client.send('JOIN', key ? [channel, key] : [channel]);
    this.waitingJoins.clear();
  }

  private owner(account: string | null): string {
    return account ? this.client.fold(account) : '';
  }

  private saveQueries(): void {
    if (!this.queries) return;
    this.queries.open = this.buffers.peek().filter((b) => b.kind === 'query').map((b) => b.name.peek());
    saveQueries(this.queries);
  }

  /** Show the direct conversations of the last visit again. */
  private restoreQueries(): void {
    if (this.queries) return;
    const saved = savedQueries(this.owner(this.client.account.peek()));
    for (const name of saved.open) this.buffer(name, 'query');
    this.queries = saved;
  }

  /** Find the direct conversations in which something happened while this
   * client was away (with an account: a guest has no other visit). */
  private async catchUp(): Promise<void> {
    const { client, queries } = this;
    if (!queries) return;
    if (!client.account.peek() || !['labeled-response', 'batch', 'draft/chathistory'].every((cap) => client.has(cap))) {
      this.caughtUp = true;
      return;
    }
    const news = new Map<string, number>();
    // Oldest first, at most a page at a time.
    let since = queries.seen || Date.now() - FIRST_LOOK_MS;
    for (;;) {
      let lost = false;
      // (A server whose clock is ahead has messages from tomorrow.)
      const until = formatTime(Date.now() + 24 * 60 * 60 * 1000);
      const answer = await client.request('CHATHISTORY', ['TARGETS', `timestamp=${formatTime(since)}`, `timestamp=${until}`, String(TARGETS_PAGE)], {}, { quiet: true, lost: () => (lost = true) });
      if (lost || answer.some((m) => m.command === 'FAIL')) return;
      const targets = answer.filter((m) => m.command === 'CHATHISTORY' && m.params[0] === 'TARGETS');
      for (const { params } of targets) news.set(params[1] ?? '', parseTime(params[2]));
      const last = Math.max(since, ...targets.map((m) => parseTime(m.params[2])));
      if (targets.length < TARGETS_PAGE || last === since) break;
      since = last;
    }
    this.showNews(queries, [...news].filter(([name]) => name && !client.isChannel(name)));
    this.caughtUp = true;
  }

  private showNews(queries: SavedQueries, news: [string, number][]): void {
    const { closed } = queries;
    const found = news.filter(([name, time]) => (closed.get(this.key(name)) ?? 0) < time && !this.ignored.has(name));
    found.sort((a, b) => b[1] - a[1]);
    for (const [i, [name, time]] of found.entries()) {
      const buffer = this.buffer(name, 'query');
      if (i < NEWS_LOADED && !buffer.loadingHistory.peek() && lastTime(buffer) < time) this.requestHistory(buffer);
    }
    queries.seen = Math.max(queries.seen, ...found.map(([, time]) => time));
    this.saveQueries();
  }
}

/** Commands an ignored person is not heard with. */
const HIDEABLE = new Set(['PRIVMSG', 'NOTICE', 'TAGMSG', 'INVITE']);
/** Answers that mean a channel cannot be joined (now). */
const JOIN_REFUSED = new Set([403, 405, 407, 437, 471, 473, 474, 476, 477]);

/** Whether `label` is one the client itself put on a question (see
 * `IrcClient.request`). */
const asked = (label: string | undefined): boolean => /^l\d/.test(label ?? '');

/** How long leaving a conversation waits for what was written there. */
const LEAVE_MS = 5000;

/** The label of our typing notices. */
const TYPING_LABEL = 'typing';

/** Whether `msg` says that the server did not do what we asked for. */
const isRefusal = (msg: Message): boolean => msg.command === 'FAIL' || /^[45]\d\d$/.test(msg.command);

const redacted = ({ crypt: _, ...line }: Line): Line => ({ ...line, redacted: true, text: '' });

/** The time of the newest message in `buffer`. */
const lastTime = (buffer: Buffer): number => buffer.lines.peek().findLast((l) => isMessage(l.kind))?.time ?? 0;

const kickText = (nick: string, reason: string): string => `${nick}${reason ? `: ${reason}` : ''}`;

/** The reaction a `TAGMSG` sets or takes back. */
function reactionOf(msg: Message): Reaction | null {
  const on = msg.tags['+draft/react'];
  const emoji = on || msg.tags['+draft/unreact'];
  const target = replyTag(msg.tags);
  return emoji && target ? { target, emoji, nick: msg.source?.name ?? '', on: Boolean(on) } : null;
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
