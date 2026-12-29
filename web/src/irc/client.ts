/**
 * An IRC-over-WebSocket session: CAP 302 negotiation, SASL (PLAIN /
 * SCRAM-SHA-256 / WEBAUTHN passkeys), batches (chathistory, draft/multiline) and automatic
 * reconnection with backoff. UI-independent: consumers subscribe to
 * messages and state changes.
 */

import { signal, type Signal } from '@bquery/bquery/reactive';

import { type Message, type Tags, fold, parse, serialize } from './message';
import { t } from '../i18n';
import { ScramSha256, chunkAuthenticate, fromBase64, plainPayload, toBase64 } from './sasl';
import { ACTION_OVERHEAD, restoreFormatting, splitStandalone, splitText, textBudget, utf8Bytes } from './split';

/** Lines the client sends at once, then per second: below ferrixd's default
 * inbound limit (a burst of 20, then 10 a second), with room for a margin. */
const SEND_BURST = 14;
const SEND_RATE = 6;
/** What a piece of a key upload costs (`KEYS DATA`). */
const KEY_PIECE_COST = 0.1;
/** The least a line of a multiline batch may cost (see `batchLineCost`). */
const MIN_BATCH_LINE_COST = 0.1;

export type ConnectionState = 'disconnected' | 'connecting' | 'registering' | 'connected';

export interface Credentials {
  account: string;
  /** Absent for passkey logins. */
  password?: string;
  /** Log in with a passkey (SASL `WEBAUTHN`); `account` may then be empty
   * to pick any passkey for this site. */
  passkey?: boolean;
  /** `password` is a login token (`ACCOUNT LOGINTOKEN`): sent with PLAIN,
   * the only mechanism that checks one. A typed password goes by SCRAM where
   * offered, even one that happens to start like a token. */
  token?: boolean;
}

/** How a login token from `ACCOUNT LOGINTOKEN` starts. */
export const LOGIN_TOKEN_PREFIX = 'fxlt1.';

/** Answers a `WEBAUTHN` challenge with an assertion (JSON). */
export type PasskeyAsserter = (request: import('../passkey').PasskeyRequest) => Promise<string>;

export interface ConnectOptions {
  url: string;
  nick: string;
  realname?: string;
  credentials?: Credentials;
}

/** A completed batch with its messages (oldest first). */
export interface Batch {
  type: string;
  params: string[];
  tags: Tags;
  messages: Message[];
}

/** Capabilities requested when offered. */
export const WANTED_CAPS = [
  'message-tags',
  'server-time',
  'echo-message',
  'batch',
  'labeled-response',
  'sasl',
  'cap-notify',
  'multi-prefix',
  'userhost-in-names',
  'away-notify',
  'account-notify',
  'account-tag',
  'extended-join',
  'chghost',
  'setname',
  'invite-notify',
  'standard-replies',
  'draft/chathistory',
  'draft/event-playback',
  'draft/read-marker',
  'draft/multiline',
  'draft/message-redaction',
  'draft/account-registration',
  'draft/channel-rename',
  'soju.im/search',
  'ferrix.chat/calls',
  'draft/metadata-3',
  'draft/metadata-2',
  'draft/webpush',
  'ferrix.chat/e2ee',
  'draft/bot-cmds',
  'draft/bot-tools',
  'obby.world/channel-bots',
  'obsidianirc/cmdslist',
  'obby.world/whois',
  'draft/named-modes',
];

/** A mode of channels: its type (4 is a switch) and, if it has one, its letter in `MODE`. */
export interface NamedMode {
  type: number;
  letter: string | undefined;
}

/** Longest list in a `CAP REQ`, in bytes: the server repeats it in its answer,
 * after its own name and my nick, in a line of 512 bytes. */
const MAX_CAP_REQUEST = 400;

/** `words` in as few lines of at most `max` characters as it takes. */
function inLines(words: readonly string[], max: number): string[] {
  const lines: string[] = [];
  for (const word of words) {
    const last = lines.at(-1);
    if (last !== undefined && last.length + 1 + word.length <= max) lines[lines.length - 1] = `${last} ${word}`;
    else lines.push(word);
  }
  return lines;
}

/** Batch types whose lines are processed individually when the batch ends. */
const TRANSPARENT_BATCHES = new Set(['netsplit', 'netjoin', 'metadata', 'metadata-subs', 'draft/isupport', 'obsidianirc/cmdslist']);
/** One connection of a user in a `WHOIS` answer: a batch, and a tag with its
 * number on the lines that were in it. */
export const WHOIS_SESSION = 'obby.world/whois-session';
/** Where a metadata line names its target: `METADATA <target> <key>`, `761 <me> <target> <key>`; -1 for others. */
const metadataAt = (m: Message): number => (m.command === 'METADATA' ? 0 : m.command === '761' || m.command === '766' ? 1 : -1);
/** Transparent batches whose lines are handled on arrival, not at the end. */
const MEMBERSHIP_BATCHES = new Set(['netsplit', 'netjoin']);

/** A batch whose lines are still arriving. */
type OpenBatch = Batch & { parent?: string; live?: Set<string>; renames?: Map<string, string> };

/** What may be sent before the welcome (001); the server refuses the rest
 * with 451. */
const REGISTRATION_COMMANDS = new Set(['CAP', 'AUTHENTICATE', 'NICK', 'USER', 'PING', 'PONG']);

type Listener<T> = (value: T) => void;

/** Close codes/reasons that should not be retried automatically. */
class FatalError extends Error {}

interface OutLine {
  line: string;
  cost: number;
  /** What `line` was serialized from, to cut a message again (see `refit`). */
  command: string;
  params: readonly string[];
  tags: Tags;
  /** For a line of a multiline batch: the batch's text ahead of it, whose
   * formatting it continues (see `splitBatch`). */
  before?: string;
  /** Goes ahead of ordinary lines (PONG, logout revocations). */
  first?: boolean;
  sent?: () => void;
  dropped?: () => void;
}

/** A multiline batch we opened and have not yet closed on the wire:
 * its lines and bytes against the server's `max-lines` and `max-bytes`,
 * and its text so far (lines joined by line feeds, as the receiver reads
 * it), whose formatting a later line continues. */
interface OutBatch {
  lines: number;
  bytes: number;
  open: OutLine;
  text: string;
}

const isConcat = (item: OutLine): boolean => 'draft/multiline-concat' in item.tags;

/** What a line adds to its batch's `max-bytes`: its text, and the line
 * feed that joins it to the one before (none for the first or a concat
 * line). */
function batchBytes(item: OutLine, first: boolean): number {
  return utf8Bytes(item.params[1] ?? '') + (first || isConcat(item) ? 0 : 1);
}

/** The lines `item` (to `target`) becomes when cut into `pieces`: the
 * later ones of a batch line `draft/multiline-concat`, of a message
 * messages of their own (without its label). It counts as sent once all
 * of it is. */
function cutLines(item: OutLine, target: string, pieces: readonly string[]): OutLine[] {
  const ref = item.tags.batch;
  const { sent, dropped, first } = item;
  const later: Tags = ref ? { batch: ref, 'draft/multiline-concat': '' } : Object.fromEntries(Object.entries(item.tags).filter(([key]) => key !== 'label'));
  let before = item.before ?? '';
  const items = pieces.map((piece, i): OutLine => {
    const tags = i ? later : item.tags;
    const params = [target, piece];
    // `before` matters only to a batch line (see `splitBatch`).
    const out: OutLine = { line: serialize(item.command, params, tags), cost: item.cost, command: item.command, params, tags, before, ...(first ? { first } : {}) };
    before += piece;
    return out;
  });
  const last = items.at(-1)!;
  if (sent) last.sent = sent;
  if (dropped) last.dropped = dropped;
  return items;
}

/** What a batch inside another one passes on to it. */
function nestedLines(batch: OpenBatch): Message[] {
  // The lines of a WHOIS answer keep the connection they belong to.
  if (batch.type === WHOIS_SESSION) return batch.messages.map((m) => ({ ...m, tags: { ...batch.tags, ...m.tags, [WHOIS_SESSION]: batch.params[0] ?? '' } }));
  // (An answer about several users: a batch for each in that of the label.)
  return batch.type === 'obby.world/whois' ? batch.messages : [];
}

export class IrcClient {
  readonly state: Signal<ConnectionState> = signal('disconnected');
  readonly nick: Signal<string> = signal('');
  readonly account: Signal<string | null> = signal(null);
  readonly lastError: Signal<string | null> = signal(null);
  /**
   * The server refused the credentials (SASL 904), as opposed to a
   * connection that failed before they were checked.
   */
  authRejected = false;
  /** The server asked to try the login again later (a retryable 904) and
   * the client is backing off to do so: not a failure to report. */
  authRetry = false;
  /** The server lets nobody connect without an account, and we had none. */
  accountRequired = false;
  /** The secret the last SASL attempt sent as its PLAIN password (a
   * password or a login token): what a 904 rejected, even if the stored
   * credentials changed meanwhile. */
  submittedSecret: string | null = null;
  /** Acknowledged capabilities. */
  readonly caps = new Set<string>();
  /** Offered capabilities with their values. */
  readonly available = new Map<string, string>();
  /** The commands the server lets this user use, in lower case
   * (`obsidianirc/cmdslist`); null when it did not say. */
  commands: Set<string> | null = null;
  /** RPL_ISUPPORT tokens. */
  readonly isupport = new Map<string, string>();
  /** The channel modes with their names (`draft/named-modes`). */
  readonly modeNames = new Map<string, NamedMode>();
  /** My username and host as the server shows them (welcome, CHGHOST,
   * my own echoes), once known: they size the prefix of what I send. */
  user: string | null = null;
  host: string | null = null;
  /** A bearer token for uploads (`ACCOUNT TOKEN`), while logged in. */
  readonly uploadToken: Signal<string | null> = signal(null);
  /** Runs the WebAuthn prompt for a passkey login (set by the UI). */
  passkeyAsserter: PasskeyAsserter | null = null;
  private passkeyStep = 0;
  /** A passkey reconnect needs a click (browsers want a user gesture). */
  private needsGesture = false;
  private welcomedOnce = false;
  private tokenTimer: ReturnType<typeof setTimeout> | undefined;

  private ws: WebSocket | null = null;
  private options: ConnectOptions | null = null;
  private wantReconnect = false;
  private attempt = 0;
  private retryTimer: ReturnType<typeof setTimeout> | undefined;
  private pingTimer: ReturnType<typeof setInterval> | undefined;
  private lastSeen = 0;
  /** Requests for capabilities that are not answered yet. */
  private capRequests = 0;
  private capListing = false;
  private scram: ScramSha256 | null = null;
  /** SCRAM failed once this connection: PLAIN was tried as a fallback. */
  private triedPlain = false;
  /** The paced send queue (see `send`). */
  /** Lines waiting for the send bucket. `sent` runs once a line went out,
   * `dropped` when the connection closed before it could. */
  private outQueue: OutLine[] = [];
  private outTokens = SEND_BURST;
  private outStamp = 0;
  private outTimer: ReturnType<typeof setTimeout> | undefined;
  /** Lines queued so far for each multiline batch we opened and have not
   * yet closed on the wire, against the server's `max-lines`. */
  private outBatchLines = new Map<string, OutBatch>();
  private outBatchSplits = 0;
  /** Other nicks tried for this connection after a 433 at registration. */
  private nickTries = 0;
  /** The nick the user chose last, for the next connection (null: the one
   * from the login). One the server gave is not kept. */
  readonly chosenNick: Signal<string | null> = signal(null);
  /** The nick the user asked for and the server has not confirmed yet. */
  private askedNick: string | null = null;
  private saslBuffer = '';
  /** `renames`: nick changes seen while the batch was open (folded old
   * nick to new nick), applied to the snapshot rows that arrive later. */
  private readonly openBatches = new Map<string, OpenBatch>();
  private readonly messageListeners = new Set<Listener<Message>>();
  private readonly batchListeners = new Set<Listener<Batch>>();
  private readonly closeListeners = new Set<() => void>();
  private labelSeq = 0;
  private readonly quietLabels = new Map<string, true | 'errors'>();
  private readonly pendingLabels = new Map<string, (messages: Message[]) => void>();

  constructor() {
    if (typeof window !== 'undefined') {
      window.addEventListener('online', () => this.kick());
      document.addEventListener('visibilitychange', () => {
        if (document.visibilityState === 'visible') this.kick();
      });
    }
  }

  /** Called whenever a connection ends: answers still awaited on it will
   * not come. */
  onClose(fn: () => void): () => void {
    this.closeListeners.add(fn);
    return () => this.closeListeners.delete(fn);
  }

  private closed(): void {
    for (const fn of this.closeListeners) fn();
  }

  /** Subscribe to every message not inside a batch. */
  onMessage(fn: Listener<Message>): () => void {
    this.messageListeners.add(fn);
    return () => this.messageListeners.delete(fn);
  }

  /** Subscribe to completed top-level batches. */
  onBatch(fn: Listener<Batch>): () => void {
    this.batchListeners.add(fn);
    return () => this.batchListeners.delete(fn);
  }

  get casemapping(): string {
    return this.isupport.get('CASEMAPPING') ?? 'rfc1459';
  }

  fold(name: string): string {
    return fold(name, this.casemapping);
  }

  isChannel(name: string): boolean {
    const types = this.isupport.get('CHANTYPES') ?? '#&';
    return name.length > 0 && types.includes(name[0] ?? '');
  }

  has(cap: string): boolean {
    return this.caps.has(cap);
  }

  /** Whether there is an open connection. */
  private get isOpen(): boolean {
    return this.ws?.readyState === WebSocket.OPEN;
  }

  /** Whether the server takes ordinary commands now: connected, and past
   * the welcome (the chat shows before that). */
  get ready(): boolean {
    return this.isOpen && this.state.peek() !== 'registering';
  }

  /** Connect (and keep reconnecting until {@link disconnect}). */
  connect(options: ConnectOptions): void {
    this.options = options;
    this.wantReconnect = true;
    this.attempt = 0;
    this.open();
  }

  /** The longest nick the server takes (ISUPPORT NICKLEN, else 30). */
  maxNickLength(): number {
    const n = Number(this.isupport.get('NICKLEN'));
    return Number.isInteger(n) && n > 0 ? n : 30;
  }

  /** Use these credentials (SASL) from the next connection on, e.g. after
   * an in-client `REGISTER`. */
  setCredentials(credentials: Credentials): void {
    if (this.options) this.options = { ...this.options, credentials };
  }

  /** The server's address. */
  get url(): string {
    return this.options?.url ?? '';
  }

  /** The credentials in use, if any. */
  get credentials(): Credentials | undefined {
    return this.options?.credentials;
  }

  /** Ask for a fresh upload token (`ACCOUNT TOKEN`). */
  fetchUploadToken(): void {
    this.send('ACCOUNT', ['TOKEN']);
  }

  /** Close for good. */
  disconnect(reason = 'Leaving'): void {
    this.wantReconnect = false;
    clearTimeout(this.retryTimer);
    // QUIT goes out at once, past the bucket: the connection ends with it.
    // (Lines that must reach the server first are sent with `sendFirst`.)
    if (this.ws && this.ws.readyState === WebSocket.OPEN) this.ws.send(serialize('QUIT', [reason]));
    const ws = this.ws;
    ws?.close();
    this.dropQueue();
    this.ws = null;
    this.state.value = 'disconnected';
    if (ws) this.closed();
  }

  /** Reconnect now if we should be connected but are not. */
  kick(): void {
    this.needsGesture = false;
    if (this.wantReconnect && this.state.value === 'disconnected') {
      clearTimeout(this.retryTimer);
      this.open();
    }
  }

  /** Send a line; false when there is no open connection to send it on, or
   * the server would not take it yet (see `ready`).
   * Lines go out through a token bucket below the server's inbound flood
   * limit: joining (or rejoining after a reconnect) many channels at once
   * queues the extra lines instead of getting the connection dropped as a
   * flood. A PONG jumps the queue. `hooks.dropped` runs when the line is
   * forgotten instead, the connection having closed before it went out. */
  send(command: string, params: readonly string[] = [], tags: Tags = {}, hooks: Pick<OutLine, 'sent' | 'dropped'> = {}): boolean {
    return this.enqueue(command, params, tags, hooks);
  }

  /** Send a line ahead of everything waiting for the send bucket, and
   * resolve once it went out (true) or the connection closed first
   * (false). For lines that must reach the server before a disconnect,
   * such as a logout's token revocations. */
  sendFirst(command: string, params: readonly string[] = []): Promise<boolean> {
    return new Promise((resolve) => {
      const queued = this.enqueue(command, params, {}, { first: true, sent: () => resolve(true), dropped: () => resolve(false) });
      if (!queued) resolve(false);
    });
  }

  /** The server's limits on one multiline batch (`draft/multiline`
   * `max-bytes`, `max-lines`): bytes of the lines' text joined by line
   * breaks, and lines. */
  multilineLimits(): { maxBytes: number; maxLines: number } {
    const limits = new Map((this.available.get('draft/multiline') ?? '').split(',').map((kv) => kv.split('=') as [string, string]));
    const limit = (key: string, fallback: number) => {
      const value = Number(limits.get(key));
      return Number.isInteger(value) && value > 0 ? value : fallback;
    };
    return { maxBytes: limit('max-bytes', 4096), maxLines: limit('max-lines', Infinity) };
  }

  private costOf(command: string, params: readonly string[], tags: Tags): number {
    // A piece of a key upload: the server charges a tenth.
    if (command === 'KEYS' && params[0] === 'DATA' && tags['+ferrix.chat/data']) return KEY_PIECE_COST;
    return tags.batch ? this.batchLineCost() : 1;
  }

  /** What a line of a multiline batch costs in the send bucket: what the
   * server says it charges (`ISUPPORT ferrix.chat/MULTILINE-COST`), else a
   * full command, as any server without that discount counts it. */
  private batchLineCost(): number {
    const advertised = Number(this.isupport.get('ferrix.chat/MULTILINE-COST'));
    return Number.isFinite(advertised) && advertised > 0 ? Math.min(1, Math.max(MIN_BATCH_LINE_COST, advertised)) : 1;
  }

  /** The bytes a `command target :text` from us leaves for its text, as
   * the server relays it: from our nick, user and host as it shows them,
   * else an upper bound from ISUPPORT USERLEN / HOSTLEN. */
  textBudget(target: string, command = 'PRIVMSG'): number {
    const len = (key: string) => {
      const n = Number(this.isupport.get(key));
      return Number.isInteger(n) && n > 0 ? n : undefined;
    };
    return textBudget({ nick: this.nick.value, user: this.user ?? undefined, host: this.host ?? undefined, userLen: len('USERLEN'), hostLen: len('HOSTLEN') }, target, command);
  }

  /**
   * Cut the message at the head of the queue again if it no longer fits
   * the 512-byte line as relayed. Messages are cut when queued, for the
   * nick and host known then; a NICK or a new host (CHGHOST, 396) while
   * they wait for the send bucket makes the relayed prefix longer, and the
   * server would cut off their end. A line of a multiline batch becomes
   * several, the later ones `draft/multiline-concat` (a batch they take
   * past `max-lines` is split in two, see `splitBatch`); any other message
   * becomes several messages (a `/me` several whole ACTIONs). Other lines
   * are left alone.
   */
  private refit(): void {
    const item = this.outQueue[0];
    if (!item || (item.command !== 'PRIVMSG' && item.command !== 'NOTICE') || item.params.length !== 2) return;
    const [target, text] = item.params as [string, string];
    const budget = this.textBudget(target, item.command);
    if (utf8Bytes(text) <= budget) return;
    const ref = item.tags.batch;
    const action = /^\x01ACTION ([\s\S]*)\x01$/.exec(text);
    let pieces: string[];
    try {
      if (ref) pieces = splitText(text, budget);
      else if (action) pieces = splitStandalone(action[1]!, budget - ACTION_OVERHEAD).map((piece) => `\x01ACTION ${piece}\x01`);
      else if (text.startsWith('\x01')) return; // another CTCP: not cut
      else pieces = splitStandalone(text, budget);
    } catch {
      return; // no room to cut into: the server cuts it instead
    }
    if (pieces.length < 2) return;
    const batch = ref ? this.outBatchLines.get(ref) : undefined;
    if (ref && !batch) return; // not a batch of ours
    const items = cutLines(item, target, pieces);
    this.outQueue.splice(0, 1, ...items);
    if (ref && batch) {
      batch.lines += pieces.length - 1;
      this.splitBatch(ref);
    }
  }

  /**
   * Keep the batch `ref` within the server's `max-lines` and `max-bytes`
   * (a batch over either is refused whole): close it after as many lines as it may hold and
   * carry its queued rest in a new batch, opened like it, and so on. The
   * first line of the new batch starts a new message (a batch may not
   * start with a concat line), so nothing of the text is lost; it starts
   * with the formatting codes in effect there, so it looks the same.
   */
  private splitBatch(ref: string): void {
    const batch = this.outBatchLines.get(ref);
    const { maxLines, maxBytes } = this.multilineLimits();
    if (!batch || (batch.lines <= maxLines && batch.bytes <= maxBytes)) return;
    const queued = this.outQueue.flatMap((item, i) => (item.tags.batch === ref ? [i] : []));
    // What went out already, then as many queued lines as still fit.
    let lines = batch.lines - queued.length;
    let bytes = batch.bytes - queued.reduce((sum, i, n) => sum + batchBytes(this.outQueue[i]!, lines + n === 0), 0);
    const keep = queued.findIndex((i) => {
      bytes += batchBytes(this.outQueue[i]!, lines === 0);
      return ++lines > maxLines || bytes > maxBytes;
    });
    if (keep === -1) return;
    const cut = queued[Math.max(1, keep)];
    if (cut === undefined) return;
    const fresh = `${ref}s${(++this.outBatchSplits).toString(36)}`;
    const [, type = 'draft/multiline', ...rest] = batch.open.params;
    const line = (command: string, params: readonly string[], tags: Tags, from?: OutLine): OutLine => ({
      ...from,
      line: serialize(command, params, tags),
      cost: from?.cost ?? 1,
      command,
      params,
      tags,
    });
    const open = line('BATCH', [`+${fresh}`, type, ...rest], batch.open.tags);
    let moved = 0;
    let movedBytes = 0;
    let freshBytes = 0;
    for (let i = cut; i < this.outQueue.length; i++) {
      const item = this.outQueue[i]!;
      if (item.tags.batch === ref) {
        const tags: Tags = { ...item.tags, batch: fresh };
        let params = item.params;
        movedBytes += batchBytes(item, false);
        if (!moved++) {
          delete tags['draft/multiline-concat'];
          const [target, text = ''] = params;
          params = [target!, restoreFormatting(item.before ?? '', text) + text];
        }
        this.outQueue[i] = line(item.command, params, tags, item);
        // It starts a message now: its restore codes are its context, not
        // to be applied again on top of the text before it when it is cut.
        if (moved === 1) this.outQueue[i]!.before = '';
        freshBytes += batchBytes(this.outQueue[i]!, moved === 1);
      } else if (item.command === 'BATCH' && item.params[0] === `-${ref}`) {
        this.outQueue[i] = line('BATCH', [`-${fresh}`], item.tags, item);
      }
    }
    this.outQueue.splice(cut, 0, line('BATCH', [`-${ref}`], {}), open);
    batch.lines -= moved;
    batch.bytes -= movedBytes;
    this.outBatchLines.set(fresh, { lines: moved, bytes: freshBytes, open, text: batch.text });
    this.splitBatch(fresh);
  }

  private enqueue(command: string, params: readonly string[], tags: Tags, hooks: Pick<OutLine, 'first' | 'sent' | 'dropped'> = {}): boolean {
    if (!(REGISTRATION_COMMANDS.has(command) ? this.isOpen : this.ready)) return false;
    if (command === 'NICK' && this.state.peek() === 'connected') this.askedNick = params[0] ?? null;
    // A line of a client batch (a multiline message) is part of one message:
    // the server charges it a fraction of a command, and so does the bucket.
    const item: OutLine = { line: serialize(command, params, tags), cost: this.costOf(command, params, tags), command, params, tags, ...hooks };
    this.noteBatch(item);
    if (command === 'PONG') item.first = true;
    if (item.first) {
      // After the lines already let ahead, so they keep their order.
      const at = this.outQueue.findIndex((queued) => !queued.first);
      this.outQueue.splice(at === -1 ? this.outQueue.length : at, 0, item);
    } else {
      this.outQueue.push(item);
    }
    this.flushOut();
    return true;
  }

  /** Count a line for the client batch it opens or is in. */
  private noteBatch(item: OutLine): void {
    const { command, params, tags } = item;
    if (command === 'BATCH' && params[0]?.startsWith('+')) this.outBatchLines.set(params[0].slice(1), { lines: 0, bytes: 0, open: item, text: '' });
    const batch = tags.batch ? this.outBatchLines.get(tags.batch) : undefined;
    if (!batch) return;
    const first = batch.lines++ === 0;
    batch.bytes += batchBytes(item, first);
    // A line feed between lines: formatting codes do not run across it.
    item.before = batch.text + (first || isConcat(item) ? '' : '\n');
    batch.text = item.before + (params[1] ?? '');
  }

  /** Forget the queued lines (the connection is gone) and tell their
   * senders. */
  private dropQueue(): void {
    clearTimeout(this.outTimer);
    const dropped = this.outQueue;
    this.outQueue = [];
    this.outBatchLines.clear();
    for (const item of dropped) item.dropped?.();
  }

  /** Lines waiting for the send bucket (for tests and diagnostics). */
  get queued(): number {
    return this.outQueue.length;
  }

  private flushOut(): void {
    const ws = this.ws;
    clearTimeout(this.outTimer);
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      this.dropQueue();
      return;
    }
    const now = Date.now();
    this.outTokens = Math.min(SEND_BURST, this.outTokens + (Math.max(0, now - this.outStamp) / 1000) * SEND_RATE);
    this.outStamp = now;
    while (this.outQueue.length) {
      this.refit();
      const next = this.outQueue[0];
      if (!next || this.outTokens < next.cost) break;
      this.outQueue.shift();
      this.outTokens -= next.cost;
      ws.send(next.line);
      if (next.command === 'BATCH' && next.params[0]?.startsWith('-')) this.outBatchLines.delete(next.params[0].slice(1));
      next.sent?.();
    }
    const next = this.outQueue[0];
    if (next) this.outTimer = setTimeout(() => this.flushOut(), Math.max(20, ((next.cost - this.outTokens) / SEND_RATE) * 1000));
  }

  /** Send with a `label` and resolve with the labelled response (or after
   * a timeout with what arrived). Falls back to an immediate resolve.
   * `first` sends it ahead of the send bucket's queue, as `sendFirst`;
   * `sent` runs once the line has gone out, `lost` when no answer came. */
  request(
    command: string,
    params: readonly string[] = [],
    tags: Tags = {},
    { first = false, timeoutMs = 15_000, sent, lost, quiet = false }: { first?: boolean; timeoutMs?: number; sent?: (label?: string) => void; lost?: () => void; quiet?: boolean | 'errors' } = {},
  ): Promise<Message[]> {
    if (!this.has('labeled-response')) {
      this.enqueue(command, params, tags, sent ? { first, sent } : { first });
      return Promise.resolve([]);
    }
    const label = `l${++this.labelSeq}`;
    // The answer is for the caller alone: not for the batch listeners too.
    // (An error in a single line is shown all the same, unless `quiet` says
    // that it is for the caller, too.)
    if (quiet) this.quietLabels.set(label, quiet);
    return new Promise((resolve) => {
      let timer: ReturnType<typeof setTimeout> | undefined;
      const give = () => {
        this.pendingLabels.delete(label);
        lost?.();
        resolve([]);
      };
      const dropped = () => {
        this.quietLabels.delete(label);
        give();
      };
      this.pendingLabels.set(label, (messages) => {
        clearTimeout(timer);
        resolve(messages);
      });
      // The wait for an answer starts when the line goes out, not while it
      // waits for the send bucket; a line never sent resolves empty.
      const queued = this.enqueue(command, params, { ...tags, label }, {
        first,
        sent: () => {
          // (A quiet answer after that is still not for the listeners.)
          timer = setTimeout(give, timeoutMs);
          sent?.(label);
        },
        dropped,
      });
      if (!queued) dropped();
    });
  }

  private open(): void {
    const options = this.options;
    if (!options) return;
    this.caps.clear();
    this.available.clear();
    this.isupport.clear();
    this.modeNames.clear();
    this.user = null;
    this.host = null;
    this.commands = null;
    this.openBatches.clear();
    this.quietLabels.clear();
    this.triedPlain = false;
    this.nickTries = 0;
    this.askedNick = null;
    // A new connection starts with a full bucket and nothing left over.
    this.dropQueue();
    this.outTokens = SEND_BURST;
    this.outStamp = Date.now();
    clearTimeout(this.outTimer);
    this.submittedSecret = null;
    // A new connection starts without the previous attempt's rejection.
    // (`authRetry` stays: the server said the credential was not checked,
    // so a network failure before its next answer keeps reconnecting; any
    // SASL answer on this connection sets it afresh.)
    this.authRejected = false;
    this.state.value = 'connecting';
    let ws: WebSocket;
    try {
      ws = new WebSocket(options.url, ['text.ircv3.net']);
    } catch (err) {
      this.lastError.value = String(err);
      this.scheduleReconnect();
      return;
    }
    this.ws = ws;
    ws.onopen = () => {
      this.state.value = 'registering';
      this.lastSeen = Date.now();
      this.capListing = true;
      this.capRequests = 0;
      this.send('CAP', ['LS', '302']);
      this.send('NICK', [this.chosenNick.peek() ?? options.nick]);
      this.send('USER', [options.nick.toLowerCase().replace(/[^a-z0-9]/g, '') || 'web', '0', '*', options.realname ?? options.nick]);
      clearInterval(this.pingTimer);
      this.pingTimer = setInterval(() => this.keepalive(), 30_000);
    };
    ws.onmessage = (event: MessageEvent) => {
      this.lastSeen = Date.now();
      const text = typeof event.data === 'string' ? event.data : '';
      for (const line of text.split(/\r?\n/)) {
        const msg = parse(line);
        if (msg) {
          try {
            this.handle(msg);
          } catch (err) {
            if (err instanceof FatalError) {
              this.lastError.value = err.message;
              // Before the first welcome this ends the attempt (the login
              // screen shows why). A session that was in (its nick taken
              // on a reconnect, say) waits for "Reconnect" instead: no
              // loop, and no dead end.
              if (this.welcomedOnce) this.needsGesture = true;
              else this.wantReconnect = false;
              ws.close();
              return;
            }
            console.error(err);
          }
        }
      }
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      clearInterval(this.pingTimer);
      this.ws = null;
      this.dropQueue();
      this.state.value = 'disconnected';
      this.closed();
      this.scheduleReconnect();
    };
    ws.onerror = () => {
      this.lastError.value ??= t('errors.connection');
    };
  }

  /** The folded metadata target, with `*` (oneself) as one's own nick. */
  private metadataTarget(target: string): string {
    return this.fold(target === '*' ? this.nick.value : target);
  }

  /** A metadata row's target moved to `to` (or the row as is). */
  private retargetRow(m: Message, old: string, to: string): Message {
    const at = metadataAt(m);
    if (at < 0 || this.fold(m.params[at] ?? '') !== old) return m;
    const params = [...m.params];
    params[at] = to;
    return { ...m, params };
  }

  /** A row arriving in an open batch, moved along the nick changes seen
   * since the batch opened: it was captured before them. */
  private reconcileRow(b: { renames?: Map<string, string> }, m: Message): Message {
    if (!b.renames?.size) return m;
    let row = m;
    for (const [old, to] of b.renames) row = this.retargetRow(row, old, to);
    return row;
  }

  private retargetBufferedMetadata(from: string, to: string): void {
    const old = this.fold(from);
    const next = this.fold(to);
    if (old === next) return;
    for (const b of this.openBatches.values()) {
      b.messages = b.messages.map((m) => this.retargetRow(m, old, to));
      // Later rows of this batch follow too (a chain ends at the latest
      // nick); a nick taken over by someone else no longer moves rows,
      // which from now on are the new holder's.
      const renames = (b.renames ??= new Map());
      for (const [key, target] of renames) if (this.fold(target) === old) renames.set(key, to);
      renames.delete(next);
      renames.set(old, to);
      if (b.live) b.live = new Set([...b.live].map((k) => (k.startsWith(`${old}\0`) ? `${this.fold(to)}${k.slice(old.length)}` : k)));
    }
  }

  private keepalive(): void {
    if (Date.now() - this.lastSeen > 90_000) {
      this.ws?.close();
      return;
    }
    this.send('PING', [`ferrix-${Date.now()}`]);
  }

  private scheduleReconnect(): void {
    if (!this.wantReconnect || this.needsGesture) return;
    const delay = Math.min(60_000, 1000 * 2 ** this.attempt) * (0.75 + Math.random() * 0.5);
    this.attempt = Math.min(this.attempt + 1, 6);
    clearTimeout(this.retryTimer);
    this.retryTimer = setTimeout(() => this.open(), delay);
  }

  private emit(msg: Message): void {
    for (const fn of this.messageListeners) fn(msg);
  }

  private handle(msg: Message): void {
    if (msg.command === 'BATCH') {
      this.handleBatch(msg);
      return;
    }
    // Batches: collect members until the batch ends.
    const open = msg.tags.batch ? this.openBatches.get(msg.tags.batch) : undefined;
    if (open) {
      this.handleBatched(open, msg);
      return;
    }
    this.noteLiveMetadata(msg);
    this.answerLabel(msg.tags.label, [msg]);
    this.learnUserHost(msg);
    if (this.quietLabels.get(msg.tags.label ?? '') === 'errors' && /^[45]\d\d$/.test(msg.command)) {
      this.quietLabels.delete(msg.tags.label ?? '');
      return;
    }
    switch (msg.command) {
      case 'PING':
        this.send('PONG', msg.params);
        return;
      case 'CAP':
        this.handleCap(msg);
        return;
      case 'AUTHENTICATE':
        void this.handleAuthenticate(msg.params[0] ?? '+');
        return;
      case '904':
        this.saslFailed(msg);
        return;
    }
    this.handleLogin(msg);
    this.handleSession(msg);
    this.emit(msg);
  }

  /** A line inside the open batch `open`. */
  private handleBatched(open: OpenBatch, msg: Message): void {
    // Netjoin/netsplit lines take effect as they arrive, in order with
    // unbatched lines around them (a KICK inside a netjoin's span must
    // not be undone by replaying the JOIN at the batch's end).
    if (MEMBERSHIP_BATCHES.has(open.type) && !open.parent && !open.tags.label) this.handle(unbatched(msg));
    else open.messages.push(this.reconcileRow(open, msg));
  }

  /** What an unbatched line changes about metadata replies still open. */
  private noteLiveMetadata(msg: Message): void {
    // A live metadata change that arrives while a metadata reply is still
    // open is newer than that reply's snapshot of the same key.
    // (draft/metadata-3 reports it as 761/766, like a reply.)
    const at = metadataAt(msg);
    if (at >= 0 && msg.params.length >= at + 2) {
      const key = `${this.metadataTarget(msg.params[at] ?? '')}\0${msg.params[at + 1]}`;
      for (const b of this.openBatches.values()) if (b.type === 'metadata') (b.live ??= new Set()).add(key);
    }
    // A nick change while metadata is buffered: the buffered values (and
    // the live changes that outrank them) move to the new nick, so the
    // replay neither lands on the old name nor overwrites newer values.
    if (msg.command === 'NICK' && msg.source?.name && msg.params[0]) this.retargetBufferedMetadata(msg.source.name, msg.params[0]);
  }

  /** Hand `messages` to whoever waits for the answer to `label`; whether
   * anyone did. */
  private answerLabel(label: string | undefined, messages: Message[]): boolean {
    const waiting = label ? this.pendingLabels.get(label) : undefined;
    if (!label || typeof waiting !== 'function') return false;
    waiting(messages);
    this.pendingLabels.delete(label);
    return true;
  }

  /** The numerics around logging in and getting a nick. */
  private handleLogin(msg: Message): void {
    switch (msg.command) {
      case '900':
        this.account.value = msg.params[2] ?? null;
        if (this.state.value === 'connected') this.fetchUploadToken();
        break;
      case '901':
        this.account.value = null;
        this.uploadToken.value = null;
        break;
      case '903':
        this.send('CAP', ['END']);
        break;
      case '902':
      case '905':
      case '906':
        throw new FatalError(msg.params.at(-1) ?? 'SASL authentication failed');
      case '001':
        this.welcomed(msg.params[0]);
        break;
      case '432':
      case '433':
        if (this.state.value === 'registering') this.nickRefused(msg);
        break;
    }
  }

  /** What else changes the state of this connection. */
  private handleSession(msg: Message): void {
    switch (msg.command) {
      case 'NOTE':
        this.receiveUploadToken(msg.params);
        break;
      case '005':
        for (const token of msg.params.slice(1, -1)) this.learnIsupport(token);
        break;
      case 'CMDSLIST':
        this.learnCommands(msg.params);
        break;
      case '964':
        this.learnModes(msg.params.slice(1));
        break;
      case 'NICK':
        if (msg.source && this.fold(msg.source.name) === this.fold(this.nick.value)) {
          this.nick.value = msg.params[0] ?? this.nick.value;
          if (this.nick.value === this.askedNick) this.chosenNick.value = this.askedNick;
          this.askedNick = null;
        }
        break;
      case 'ERROR':
        this.lastError.value = msg.params[0] ?? 'Disconnected';
        break;
      case 'FAIL':
        if (msg.params[0] === '*' && msg.params[1] === 'ACCOUNT_REQUIRED') {
          this.accountRequired = true;
          throw new FatalError(t('login.accountRequired'));
        }
        if (msg.params[0] === 'AUTHENTICATE' || (this.state.value === 'registering' && msg.params[0] === 'NICK')) {
          throw new FatalError(msg.params.at(-1) ?? t('errors.login'));
        }
        break;
    }
  }

  /** 904: try PLAIN, try again later, or give up. */
  private saslFailed(msg: Message): void {
    // Accounts without stored SCRAM credentials can only use PLAIN.
    if (this.scram && !this.triedPlain) {
      this.triedPlain = true;
      this.scram = null;
      this.send('AUTHENTICATE', ['PLAIN']);
      return;
    }
    const reason = msg.params.at(-1);
    // ferrixd answers a login it did not check (throttled, or too
    // many password checks at once) with a 904 that says to try again:
    // the secret was not rejected.
    this.authRejected = !/try again/i.test(reason ?? '');
    this.authRetry = false;
    // A reconnect of a session that was logged in, or a remembered login
    // (a token): the credential still stands, so back off and reconnect
    // as usual, even before the first welcome.
    if (!this.authRejected && (this.welcomedOnce || this.options?.credentials?.token)) {
      this.authRetry = true;
      this.lastError.value = reason ?? 'SASL authentication failed';
      this.ws?.close();
      return;
    }
    throw new FatalError(reason ?? 'SASL authentication failed');
  }

  private welcomed(nick: string | undefined): void {
    this.nick.value = nick ?? this.nick.value;
    this.state.value = 'connected';
    this.attempt = 0;
    this.lastError.value = null;
    this.authRejected = false;
    this.authRetry = false;
    this.welcomedOnce = true;
    if (this.account.value) this.fetchUploadToken();
  }

  private receiveUploadToken(params: string[]): void {
    if (params[0] !== 'ACCOUNT' || params[1] !== 'TOKEN' || !params[3]) return;
    this.uploadToken.value = params[3];
    // Renew well before the 12-hour expiry.
    clearTimeout(this.tokenTimer);
    this.tokenTimer = setTimeout(() => this.fetchUploadToken(), 6 * 60 * 60 * 1000);
  }

  /** `[*] <type>:<name>[=[<symbol>]<letter>]…`: types we do not know are left out. */
  private learnModes(params: string[]): void {
    for (const item of params.flatMap((p) => p.split(' '))) {
      const [, type, name, letter] = /^([1-5]):([^=]+)(?:=.?(.))?$/.exec(item) ?? [];
      if (type && name) this.modeNames.set(name, { type: Number(type), letter });
    }
  }

  private learnIsupport(token: string): void {
    const eq = token.indexOf('=');
    if (token.startsWith('-')) this.isupport.delete(token.slice(1));
    else if (eq === -1) this.isupport.set(token, '');
    else this.isupport.set(token.slice(0, eq), token.slice(eq + 1));
  }

  /** `+join -kill`: what this user can use now, or no longer. */
  private learnCommands(changes: string[]): void {
    this.commands ??= new Set();
    for (const change of changes) {
      const name = change.slice(1).toLowerCase();
      if (change.startsWith('+')) this.commands.add(name);
      else if (change.startsWith('-')) this.commands.delete(name);
    }
  }

  /** Whether the server offers `command`, as far as it told us. */
  offers(command: string): boolean {
    return this.commands?.has(command.toLowerCase()) ?? true;
  }

  /** The server does not take our nick, before the welcome. */
  private nickRefused(msg: Message): void {
    const refused = msg.params[1];
    // The one chosen last is taken (or no longer allowed) by now: back to
    // the one from the login.
    const chosen = this.chosenNick.peek();
    if (chosen && this.options && chosen !== this.options.nick && refused === chosen) {
      this.chosenNick.value = null;
      this.send('NICK', [this.options.nick]);
      return;
    }
    // An invalid nick never gets a welcome: stop here with the reason
    // instead of waiting for the server's registration timeout.
    if (msg.command === '432') throw new FatalError(t('login.badNick', { nick: refused ?? this.options?.nick ?? '' }));
    // Taken: try the nick with a `_`, then with a few random digits
    // (a nick at the length limit cannot grow), and give up after a
    // few tries instead of looping.
    if (++this.nickTries > 4) throw new FatalError(t('login.nickInUse', { nick: this.options?.nick ?? '' }));
    const base = this.options?.nick ?? refused ?? 'web';
    const suffix = this.nickTries === 1 ? '_' : String(Math.floor(Math.random() * 900) + 100);
    this.send('NICK', [`${base.slice(0, Math.max(1, this.maxNickLength() - suffix.length))}${suffix}`]);
  }

  /** Keep my username and host as the server shows them. */
  private learnUserHost(msg: Message): void {
    const mine = (name: string | undefined) => !!name && !!this.nick.value && this.fold(name) === this.fold(this.nick.value);
    if (msg.command === '001') {
      // "Welcome to the … Network, nick!user@host"
      const mask = /(\S+)!(\S+)@(\S+)\s*$/.exec(msg.params.at(-1) ?? '');
      if (mask && mask[1] === msg.params[0]) {
        this.user = mask[2] ?? null;
        this.host = mask[3] ?? null;
      }
    } else if (msg.command === 'CHGHOST' && mine(msg.source?.name) && msg.params.length >= 2) {
      this.user = msg.params[0] ?? null;
      this.host = msg.params[1] ?? null;
    } else if (msg.command === '396' && msg.params[1]) {
      // RPL_VISIBLEHOST: `[user@]host`
      const at = msg.params[1].lastIndexOf('@');
      if (at > 0) this.user = msg.params[1].slice(0, at);
      this.host = msg.params[1].slice(at + 1);
    } else if (msg.source?.user && msg.source.host && mine(msg.source.name)) {
      this.user = msg.source.user;
      this.host = msg.source.host;
    }
  }

  private handleBatch(msg: Message): void {
    const ref = msg.params[0] ?? '';
    const id = ref.slice(1);
    if (ref.startsWith('+')) {
      const parent = msg.tags.batch;
      this.openBatches.set(id, { type: msg.params[1] ?? '', params: msg.params.slice(2), tags: msg.tags, messages: [], ...(parent ? { parent } : {}) });
      return;
    }
    const batch = this.openBatches.get(id);
    this.openBatches.delete(id);
    if (!batch) return;
    const parent = batch.parent ? this.openBatches.get(batch.parent) : undefined;
    // Batches that only group lines (netsplit/netjoin, metadata replies,
    // ISUPPORT): their lines are handled one by one, as if unbatched.
    if (TRANSPARENT_BATCHES.has(batch.type)) this.replayBatch(batch, parent);
    else this.finishBatch(batch, parent);
  }

  private replayBatch(batch: OpenBatch, parent: OpenBatch | undefined): void {
    this.answerLabel(batch.tags.label, batch.messages);
    const { live } = batch;
    // Not over a newer live value of the same key.
    // (METADATA <target> <key> …, and the numerics 761/766 <me> <target> <key> …)
    const stale = (m: Message): boolean => {
      const at = metadataAt(m);
      // (`*` is oneself, whom a live update names by nick.)
      return Boolean(live && at >= 0 && live.has(`${this.metadataTarget(m.params[at] ?? '')}\0${m.params[at + 1]}`));
    };
    if (parent) {
      // Filtered here: the parent does not know which keys changed live
      // while this batch was open.
      parent.messages.push(...batch.messages.filter((m) => !stale(m)));
      return;
    }
    for (const m of batch.messages) if (!stale(m)) this.handle(unbatched(m));
  }

  private finishBatch(batch: OpenBatch, parent: OpenBatch | undefined): void {
    // A multiline batch is one logical message.
    const whole = batch.type === 'draft/multiline' ? joinMultiline(batch) : null;
    if (parent) {
      parent.messages.push(...(whole ? [whole] : nestedLines(batch)));
      return;
    }
    const answer = batch.type === 'labeled-response' || batch.type === 'obby.world/whois';
    const { label } = batch.tags;
    const awaited = this.answerLabel(label, whole ? [whole] : batch.messages);
    if ((label && this.quietLabels.delete(label)) || (awaited && answer)) return;
    if (whole) {
      this.emit(whole);
    } else if (answer) {
      // Each line answers the labelled command: it carries the label, too.
      for (const m of batch.messages) this.emit(label ? { ...m, tags: { ...m.tags, label } } : m);
    } else {
      for (const fn of this.batchListeners) fn(batch);
    }
  }

  private handleCap(msg: Message): void {
    const sub = msg.params[1]?.toUpperCase();
    const more = msg.params[2] === '*';
    const list = msg.params.at(-1) ?? '';
    switch (sub) {
      case 'LS':
      case 'NEW':
        this.offered(list, more, sub);
        break;
      case 'ACK':
        for (const cap of list.split(' ').filter(Boolean)) {
          if (cap.startsWith('-')) this.dropCap(cap.slice(1));
          else this.caps.add(cap);
        }
        if (!more) this.capAnswered();
        break;
      case 'NAK':
        if (!more) this.capAnswered();
        break;
      case 'DEL':
        for (const cap of list.split(' ')) {
          this.dropCap(cap);
          this.available.delete(cap);
        }
        break;
    }
  }

  /** The server offers the capabilities in `list` (and `more` follow): ask
   * for those we want. */
  private offered(list: string, more: boolean, sub: 'LS' | 'NEW'): void {
    for (const item of list.split(' ').filter(Boolean)) {
      const [name = '', ...value] = item.split('=');
      this.available.set(name, value.join('='));
    }
    if (more) return;
    const wanted = WANTED_CAPS.filter((c) => this.available.has(c) && !this.caps.has(c));
    const request = wanted.filter((c) => {
      // One version of the metadata draft, the newer one if there is a choice.
      if (c === 'draft/metadata-2') return !this.available.has('draft/metadata-3');
      return c !== 'sasl' || this.options?.credentials;
    });
    const lines = inLines(request, MAX_CAP_REQUEST);
    if (this.capListing) this.capRequests += lines.length;
    for (const line of lines) this.send('CAP', ['REQ', line]);
    if (!lines.length && sub === 'LS') this.finishCap();
  }

  /** One of our requests was answered; the last answer ends the negotiation. */
  private capAnswered(): void {
    if (this.capListing && --this.capRequests <= 0) this.finishCap();
  }

  private dropCap(cap: string): void {
    this.caps.delete(cap);
    // Nobody tells us of changes any more; the list starts anew with the capability.
    if (cap === 'obsidianirc/cmdslist' || cap === 'batch') this.commands = null;
  }

  private finishCap(): void {
    this.capListing = false;
    const creds = this.options?.credentials;
    if (creds && this.caps.has('sasl')) {
      const mechs = (this.available.get('sasl') ?? '').split(',');
      if (creds.passkey) {
        if (!mechs.includes('WEBAUTHN')) throw new FatalError(t('errors.passkeyOff'));
        this.scram = null;
        this.passkeyStep = 0;
        this.send('AUTHENTICATE', ['WEBAUTHN']);
        return;
      }
      // A login token ("stay logged in") is checked as a PLAIN password.
      if (!creds.token && mechs.includes('SCRAM-SHA-256') && typeof crypto !== 'undefined' && crypto.subtle) {
        this.scram = new ScramSha256(creds.account, creds.password ?? '');
        this.send('AUTHENTICATE', ['SCRAM-SHA-256']);
      } else {
        this.scram = null;
        this.send('AUTHENTICATE', ['PLAIN']);
      }
      return;
    }
    this.send('CAP', ['END']);
  }

  private async handleAuthenticate(chunk: string): Promise<void> {
    // Server payloads may be split into 400-byte chunks.
    if (chunk !== '+') this.saslBuffer += chunk;
    if (chunk.length === 400) return;
    const payload = this.saslBuffer;
    this.saslBuffer = '';
    const creds = this.options?.credentials;
    if (!creds) return;
    let reply: string | null;
    if (creds.passkey) {
      // First name the account (or none: any passkey for this site).
      if (this.passkeyStep++ === 0) reply = creds.account ? toBase64(creds.account) : '';
      else reply = await this.passkeyReply(payload);
    } else if (this.scram) {
      reply = payload === '' ? this.scram.first() : await this.scramReply(this.scram, payload);
    } else {
      this.submittedSecret = creds.password ?? null;
      reply = plainPayload(creds.account, creds.password ?? '');
    }
    if (reply === null) return;
    for (const line of chunkAuthenticate(reply)) this.send('AUTHENTICATE', [line]);
  }

  /** The passkey's answer to the server's challenge, or null without one. */
  private async passkeyReply(payload: string): Promise<string | null> {
    try {
      const request = JSON.parse(new TextDecoder().decode(fromBase64(payload))) as import('../passkey').PasskeyRequest;
      if (!this.passkeyAsserter) throw new Error(t('passkey.unsupported'));
      return toBase64(await this.passkeyAsserter(request));
    } catch (err) {
      this.send('AUTHENTICATE', ['*']);
      // Before the first login this ends the attempt; on a reconnect the
      // user clicks "Reconnect" to try again.
      if (this.welcomedOnce) this.needsGesture = true;
      else this.wantReconnect = false;
      this.lastError.value = (err as { name?: string }).name === 'NotAllowedError' ? t('errors.passkeyCancelled') : String((err as Error).message ?? err);
      this.ws?.close();
      return null;
    }
  }

  /** The next SCRAM message, or null when the server's was wrong. */
  private async scramReply(scram: ScramSha256, payload: string): Promise<string | null> {
    try {
      // "v=…": the server's final message.
      if (!payload.startsWith('dj')) return await scram.final(payload);
      if (scram.verify(payload)) return '';
      this.send('AUTHENTICATE', ['*']);
      this.lastError.value = t('errors.scram');
    } catch (err) {
      this.send('AUTHENTICATE', ['*']);
      this.lastError.value = String(err);
    }
    return null;
  }
}

/** `msg` without its batch, to be handled on its own. */
function unbatched(msg: Message): Message {
  const { batch: _ref, ...tags } = msg.tags;
  return { ...msg, tags };
}

/** Collapse a `draft/multiline` batch into one message. */
export function joinMultiline(batch: Batch): Message {
  const first = batch.messages[0];
  let text = '';
  batch.messages.forEach((m, i) => {
    const part = m.params[1] ?? '';
    if (i > 0 && !('draft/multiline-concat' in m.tags)) text += '\n';
    text += part;
  });
  return {
    // The batch's own tags (msgid, time) describe the whole message.
    tags: { ...first?.tags, ...batch.tags },
    ...(first?.source ? { source: first.source } : {}),
    command: first?.command ?? 'PRIVMSG',
    params: [batch.params[0] ?? first?.params[0] ?? '', text],
  };
}
