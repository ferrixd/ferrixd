/**
 * Message encryption as the chat uses it: which conversations are
 * encrypted, whom a direct one is with, and the way to the engine
 * (`e2ee/engine`), which is loaded once somebody is logged in on a server
 * that carries encrypted messages.
 *
 * A conversation that is encrypted stays so until the user turns that off.
 * What says so is kept in this browser: nothing the server says, and no
 * failure, makes the client send a plain text there.
 */

import { effect, signal } from '@bquery/bquery/reactive';

import { dropDatabase, dropLater, dropSettled } from './e2ee/drop';
import type { Engine, Kept, Opened, Reader, SealError, Status, Trust } from './e2ee/engine';
import type { Loaded } from './e2ee/load';
import { type Content, type Place, dmPlace, placeKey, samePlace } from './e2ee/wire';
import { t } from './i18n';
import type { IrcClient } from './irc/client';
import { read, write } from './remember';
import type { Buffer, Line } from './state';

/** - `off`: the server does not carry encrypted messages;
 * - `guest`: for people with an account only;
 * - `failed`: this browser cannot (see `problem`);
 * - `closed`: another tab logged out, and the keys are gone. */
export type EncryptionStatus = 'off' | 'guest' | 'failed' | 'closed' | Status;

/** What a line knows about its encryption. */
export interface Crypt {
  /** The ciphertext, to try again when a key arrives. */
  value: string;
  state: 'waiting' | 'open' | 'unknown' | 'foreign' | 'replay' | 'broken';
  trust?: Trust;
  /** The group whose keys are missing. */
  group?: string;
}

/** What is remembered in this browser for an account. */
interface Memory {
  /** Conversations (`placeKey`): `true`, or since when not any more. */
  places: Record<string, true | number>;
  /** The account behind a nick (folded) one has an encrypted conversation
   * with. */
  peers: Record<string, string>;
  /** Former names of channels. */
  names: Record<string, string[]>;
}

const KEY = 'ferrix.e2ee';
const CAP = 'ferrix.chat/e2ee';
const POLICY = 'ferrix.chat/E2EE';
/** How long to wait for a device that is starting before giving up. */
const START_MS = 45_000;
/** How long a logout waits for a browser whose storage hangs. */
const LEAVE_MS = 10_000;
/** When to read again what a failing storage did not let one read, at first
 * and at most. */
const REREAD_MS = 5000;
const REREAD_MAX_MS = 5 * 60_000;
/** How often something new may come up before it is given up to find out
 * whether a conversation is encrypted. */
const MAX_ROUNDS = 8;
/** How long a search in all channels waits to learn whether one is encrypted. */
const LEARN_MS = 3000;
/** How long the modes of a channel one is not in count as known. */
const OUTSIDE_MS = 10_000;
/** Renewed handshakes are not asked for messages older than this. */
const FRESH_MS = 10 * 60_000;

/** A copy of `entries` with nothing but them in it: nicks are the keys, and
 * `constructor` is one. */
const only = <T>(entries: Record<string, T> | undefined): Record<string, T> => Object.assign(Object.create(null) as Record<string, T>, entries);

/** An encrypted message as it came. */
interface Sealed {
  value: string;
  nick: string;
  account?: string;
  msgid?: string;
  time: number;
}

/** Why a message was not sent, in the user's language. */
export class Unsendable extends Error {}

/** The parts of the chat this needs. */
export interface Host {
  readonly buffers: { peek(): Buffer[] };
  accountOf(nick: string): string | undefined;
  /** The channel in `@#channel`, its operators; or `target` itself. */
  wholeChannel(target: string): string;
  /** The conversation `name`, also when it is not open. */
  conversation(name: string): Buffer;
  toast(text: string, kind?: 'info' | 'error', action?: { label: string; run: () => void }): void;
  /** Read again what could not be read, in these groups or (null) all. */
  unlock(groups: readonly string[] | null): void;
  /** Find out the accounts of the members of a channel. */
  learnAccounts(buffer: Buffer): Promise<void>;
  /** Find out the modes of a channel. Says whether the server told them. */
  learnModes(buffer: Buffer): Promise<boolean | 'outside'>;
}

export type Loader = (client: IrcClient, name: string, options: Parameters<typeof import('./e2ee/load').loadEngine>[2]) => Promise<Loaded>;
const loader: Loader = async (...args) => (await import('./e2ee/load')).loadEngine(...args);

export class Encryption {
  readonly status = signal<EncryptionStatus>('off');
  readonly policy = signal<'off' | 'optional' | 'required'>('off');
  /** Grows with every change of keys, trust or settings. */
  readonly version = signal(0);
  /** Why this browser cannot. */
  readonly problem = signal('');
  /** Devices of this account that wait for approval. */
  readonly waiting = signal(0);
  /** Show the settings of encryption (set by the app). */
  onSettings: (() => void) | null = null;
  engine: Engine | null = null;
  private loaded: Loaded | null = null;
  /** The keys of this device are gone or going: no new ones are made. */
  private ended = false;
  private account = '';
  private readonly lookups = new Map<string, Promise<string | undefined>>();
  private readonly looked = new Map<string, string | undefined>();
  /** Who was looked up while there was no encryption here: whether they have
   * keys was not asked. */
  private readonly keysUnasked = new Set<string>();
  /** Channels whose modes are known on this connection. A JOIN does not tell
   * them, and one says that the server takes nothing but encrypted messages. */
  private modesKnown = new WeakMap<Buffer, { at: number; outside: boolean }>();
  private modesAsked = new WeakMap<Buffer, Promise<void>>();
  /** All channels are being asked for their modes. */
  private learningAll: Promise<boolean> | null = null;
  /** Direct conversations with encrypted messages, before it is known whom
   * they are with. */
  private readonly early = new WeakSet<Buffer>();
  /** Conversations with encrypted messages that are being read. Until that is
   * done, nobody knows whether they belong there, and nothing goes out. */
  private readonly reading = new Map<Buffer, Promise<unknown>>();
  private rereading: ReturnType<typeof setTimeout> | undefined;
  private rereadMs = REREAD_MS;
  /** Everything that reads or sends goes one after the other: messages keep
   * their order. */
  private chain: Promise<unknown> = Promise.resolve();

  constructor(
    private readonly client: IrcClient,
    private readonly host: Host,
    private readonly load: Loader = loader,
  ) {
    client.onMessage((msg) => {
      if (msg.command === '005' || msg.command === '376' || msg.command === '422') this.policyChanged();
      // (`KEYS WAITING` may be lost with a connection.)
      if (msg.command === '900' || msg.command === '901') this.lookups.clear();
    });
    client.onClose(() => {
      this.lookups.clear();
      this.looked.clear();
      this.keysUnasked.clear();
      this.modesKnown = new WeakMap();
      this.modesAsked = new WeakMap();
    });
    effect(() => {
      const connected = client.state.value === 'connected';
      const account = client.account.value;
      const offered = this.policy.value !== 'off';
      if (!connected) return;
      if (!offered || !client.has(CAP) || !client.has('echo-message') || !client.has('labeled-response')) this.status.value = 'off';
      else if (!account) this.status.value = 'guest';
      else void this.start(client.fold(account));
    });
    // Published keys are replaced now and then, also while one stays.
    const timer = setInterval(() => {
      if (client.state.peek() === 'connected') void this.engine?.tend().catch(() => undefined);
    }, 3_600_000);
    (timer as { unref?: () => void }).unref?.();
  }

  private policyChanged(): void {
    const policy = this.client.isupport.get(POLICY);
    this.policy.value = policy === 'optional' || policy === 'required' ? policy : 'off';
  }

  private starting: Promise<void> | null = null;

  /** Whether the connection is not logged in to `account` any more. */
  private left(account: string): boolean {
    return this.client.state.peek() === 'connected' && this.client.fold(this.client.account.peek() ?? '') !== account;
  }

  private start(account: string): Promise<void> {
    if (this.starting) {
      // Another account's start is not this one's: after it, if that is
      // still who is logged in.
      if (this.account === account) return this.starting;
      return this.starting.then(() => (this.left(account) ? undefined : this.start(account)));
    }
    if (this.ended) {
      this.status.value = 'closed';
      return Promise.resolve();
    }
    this.starting = (async () => {
      try {
        if (this.account !== account || !this.engine) {
          this.loaded?.directory.dispose();
          this.engine = null;
          this.account = account;
          this.status.value = 'starting';
          this.loaded = await this.load(this.client, this.storeName(account), {
            account,
            label: 'web',
            changed: () => this.changed(),
            joined: (groups) => this.host.unlock(groups),
            devices: (who) => this.devicesChanged(who),
            closed: () => this.closed(),
          });
          this.engine = this.loaded.engine;
          if (this.ended) return; // A logout waits for it.
          if (this.left(account)) {
            this.loaded.directory.dispose();
            this.engine = null;
            this.account = '';
            return;
          }
          dropSettled(this.storeName(account));
        }
        await this.engine.start();
        this.problem.value = '';
        await this.changed();
        this.host.unlock(null);
        await this.lookForWaiting();
      } catch (err) {
        console.warn('Message encryption is not available', err);
        // A lost connection starts it again; what else stopped it stays.
        if (this.client.state.peek() !== 'connected' || this.ended) return;
        this.problem.value = err instanceof Error ? err.message : String(err);
        this.status.value = 'failed';
      } finally {
        this.starting = null;
      }
    })();
    return this.starting;
  }

  /** Another tab logged out and deletes the keys. */
  private closed(): void {
    if (this.ended) return;
    this.ended = true;
    this.loaded?.directory.dispose();
    this.engine = null;
    this.status.value = 'closed';
  }

  private storeName(account: string): string {
    return `ferrix-e2ee ${this.client.url} ${account}`;
  }

  private async changed(): Promise<void> {
    const { engine } = this;
    if (!engine || this.left(this.account)) return;
    this.status.value = engine.status;
    // Encrypted on another device: here, too.
    const places = await engine.places();
    const memory = this.memory();
    let more = false;
    for (const place of places) {
      if (memory.places[place] !== undefined) continue;
      memory.places[place] = true;
      more = true;
    }
    if (more) this.remember(memory);
    this.version.value++;
  }

  private devicesChanged(account: string): void {
    this.version.value++;
    this.engine?.published(account);
    if (account === this.account) void this.engine?.start().then(() => this.lookForWaiting()).catch(() => undefined);
  }

  /** Tell the user of a device that waits for approval. */
  private async lookForWaiting(): Promise<void> {
    if (this.engine?.status !== 'ready') return;
    const count = (await this.engine.ownDevices()).filter((d) => d.state === 'pending').length;
    if (count > this.waiting.peek()) this.host.toast(t('crypt.deviceWaits'), 'info', { label: t('crypt.look'), run: () => this.onSettings?.() });
    this.waiting.value = count;
  }

  // ----- what this browser remembers ------------------------------------------

  /** Whose memory it is: the account that logs in here, also when the
   * server says otherwise. */
  private owner(): string {
    return this.client.fold(this.account || this.client.account.peek() || this.client.credentials?.account || '');
  }

  /** The same for this page: what is encrypted stays so when the browser
   * keeps nothing, or another tab logs out and forgets it. */
  private readonly known = new Map<string, Partial<Memory>>();
  /** What is `known` could not be stored. */
  private unsaved = false;

  private memory(): Memory {
    const owner = this.owner();
    const all = this.unsaved ? undefined : (read(KEY) as Record<string, Partial<Memory>> | undefined);
    const stored = all && typeof all === 'object' && Object.hasOwn(all, owner) ? all[owner] : undefined;
    if (stored) this.known.set(owner, stored);
    const mine = stored ?? this.known.get(owner);
    return { places: only(mine?.places), peers: only(mine?.peers), names: only(mine?.names) };
  }

  private remember(memory: Memory): void {
    this.known.set(this.owner(), memory);
    this.unsaved = !write(KEY, { ...(read(KEY) as object | undefined), [this.owner()]: memory });
    if (this.unsaved) console.warn('This browser does not store which conversations are encrypted');
    this.version.value++;
  }

  // ----- conversations -----------------------------------------------------------

  /** Whether this conversation can be encrypted here. */
  available(buffer: Buffer): boolean {
    return buffer.kind !== 'server' && this.policy.value !== 'off' && !['off', 'guest', 'failed', 'closed'].includes(this.status.value);
  }

  /** Whether the server takes nothing else here. */
  required(buffer: Buffer): boolean {
    return this.policy.value === 'required' || (buffer.kind === 'channel' && buffer.modes.value.has('E'));
  }

  /** The account a direct conversation is with, as far as it is known. */
  peerOf(buffer: Buffer): string | undefined {
    const nick = this.client.fold(buffer.name.peek());
    return this.memory().peers[nick] ?? this.present(buffer);
  }

  /** The account that uses the nick now. */
  private present(buffer: Buffer): string | undefined {
    const nick = this.client.fold(buffer.name.peek());
    const account = this.host.accountOf(nick) || buffer.lines.peek().findLast((l) => l.account && this.client.fold(l.nick) === nick)?.account || this.looked.get(nick);
    return account && this.client.fold(account);
  }

  /** The account now behind the nick of a direct conversation, when it is
   * another one than before. */
  stranger(buffer: Buffer): string | undefined {
    if (buffer.kind !== 'query') return undefined;
    const known = this.memory().peers[this.client.fold(buffer.name.peek())];
    const now = this.present(buffer);
    return known && now && known !== now ? now : undefined;
  }

  /** The user goes on with whoever has the nick now. */
  acceptStranger(buffer: Buffer): void {
    const now = this.stranger(buffer);
    const memory = this.memory();
    if (!now) return;
    memory.peers[this.client.fold(buffer.name.peek())] = now;
    memory.places[placeKey(dmPlace(this.owner(), now))] = true;
    this.remember(memory);
  }

  private place(buffer: Buffer): Place | null {
    if (buffer.kind === 'channel') return this.client.fold(buffer.name.peek());
    const peer = this.peerOf(buffer);
    return peer ? dmPlace(this.owner(), peer) : null;
  }

  /** Whether messages here are encrypted: it is required, or turned on. */
  encrypts(buffer: Buffer): boolean {
    void this.version.value;
    if (buffer.kind === 'server') return false;
    if (this.required(buffer)) return true;
    const place = this.place(buffer);
    return place ? this.memory().places[placeKey(place)] === true : this.early.has(buffer);
  }

  /** Whether something in this conversation (or in any) is encrypted, or
   * was: turned off, it still has the messages from before. */
  secrets(buffer?: Buffer): boolean {
    const { places } = this.memory();
    if (!buffer) return this.policy.peek() === 'required' || Object.keys(places).length > 0 || this.host.buffers.peek().some((b) => this.encrypts(b));
    const place = this.place(buffer);
    return this.encrypts(buffer) || (!!place && places[placeKey(place)] !== undefined);
  }

  /** The same, once that is known. If it cannot be found out (of all
   * channels: soon), there may be. */
  async maybeSecrets(buffer?: Buffer): Promise<boolean> {
    if (this.secrets(buffer)) return true;
    if (buffer) return this.decided(buffer).then(() => this.secrets(buffer), () => true);
    this.learningAll ??= this.learnAll().finally(() => (this.learningAll = null));
    let timer: ReturnType<typeof setTimeout> | undefined;
    const late = new Promise<boolean>((resolve) => (timer = setTimeout(resolve, LEARN_MS, true)));
    const maybe = await Promise.race([this.learningAll, late]);
    clearTimeout(timer);
    return maybe || this.secrets();
  }

  /** Find out about all channels, one at a time: what the user does meanwhile
   * is not to wait behind that. Whether there is one that does not say, or
   * that is encrypted: then the others do not matter. */
  private async learnAll(): Promise<boolean> {
    for (const buffer of [...this.host.buffers.peek()]) {
      if (buffer.kind !== 'channel' || !buffer.joined.peek() || this.decide(buffer) !== 'ask') continue;
      const known = await this.decided(buffer).then(() => true, () => false);
      if (!known || this.secrets(buffer)) return true;
    }
    return false;
  }

  /** Note that encrypted messages of `buffer` are being read until `task`,
   * which says what they make of the conversation (`noticed`), is done. */
  async whileReading<T>(buffer: Buffer, task: Promise<T>): Promise<T> {
    const all = Promise.allSettled([this.reading.get(buffer), task]);
    this.reading.set(buffer, all);
    try {
      return await task;
    } finally {
      if (this.reading.get(buffer) === all) this.reading.delete(buffer);
    }
  }

  /** Whether it is not known yet if this conversation is encrypted. */
  undecided(buffer: Buffer): boolean {
    return !this.encrypts(buffer) && this.reading.has(buffer);
  }

  /** Once `decide` no longer says `ask`. Fails if it cannot be found out:
   * then nothing may go out unencrypted. */
  async decided(buffer: Buffer): Promise<void> {
    // (While one thing is found out, there may be something new to read.)
    for (let round = 0; this.decide(buffer) === 'ask'; round++) {
      if (round === MAX_ROUNDS) throw new Unsendable(t('crypt.undecided'));
      const channel = this.partOf(buffer);
      if (channel) await this.readableIn(channel);
      else if (this.undecided(buffer)) await this.reading.get(buffer);
      else if (this.modesMissing(buffer)) await this.learnModes(buffer);
      else await this.settle(buffer);
    }
  }

  /** The channel of which `buffer` (`@#channel`) is only the operators. */
  private partOf(buffer: Buffer): Buffer | null {
    const name = buffer.name.peek();
    const whole = buffer.kind === 'query' ? this.host.wholeChannel(name) : name;
    return whole === name ? null : this.host.conversation(whole);
  }

  /** Fails if `channel` is encrypted: a message for a part of its members
   * cannot be. */
  private async readableIn(channel: Buffer): Promise<void> {
    await this.decided(channel);
    if (this.decide(channel) === 'seal') throw new Unsendable(t('crypt.raw', { target: channel.name.peek() }));
  }

  /** I joined this channel, or left it: its modes may be others than before. */
  moved(buffer: Buffer): void {
    this.modesKnown.delete(buffer);
    this.modesAsked.delete(buffer);
  }

  /** `buffer` is shown: find out whether it is encrypted. */
  look(buffer: Buffer): void {
    // (Of a channel one is not in, there may be no answer but an error.)
    if (buffer.joined.peek() && this.modesMissing(buffer)) void this.learnModes(buffer).catch(() => undefined);
  }

  private modesMissing(buffer: Buffer): boolean {
    if (buffer.kind !== 'channel' || this.policy.peek() === 'off' || !this.client.has('labeled-response')) return false;
    const known = this.modesKnown.get(buffer);
    // (Of a channel one is not in, the server does not say when they change.)
    if (known && ((buffer.joined.peek() && !known.outside) || Date.now() - known.at < OUTSIDE_MS)) return false;
    return this.host.buffers.peek().includes(buffer);
  }

  private learnModes(buffer: Buffer): Promise<void> {
    const before = this.modesAsked.get(buffer);
    if (before) return before;
    const asked: Promise<void> = this.host.learnModes(buffer).then((told) => {
      // (Joined again meanwhile, or on another connection.)
      if (this.modesAsked.get(buffer) !== asked) return this.modesMissing(buffer) ? this.learnModes(buffer) : undefined;
      this.modesAsked.delete(buffer);
      if (!told) throw new Unsendable(t('crypt.undecided'));
      this.modesKnown.set(buffer, { at: Date.now(), outside: told === 'outside' });
      this.version.value++;
      return undefined;
    });
    this.modesAsked.set(buffer, asked);
    return asked;
  }

  /** What to do with a message for this conversation: with `ask`, whom it
   * is with, or whether it is encrypted, has to be found out first
   * (`decided`). */
  decide(buffer: Buffer): 'plain' | 'seal' | 'ask' {
    if (this.encrypts(buffer)) return 'seal';
    const channel = this.partOf(buffer);
    if (channel) return this.decide(channel) === 'plain' ? 'plain' : 'ask';
    if (this.undecided(buffer) || this.modesMissing(buffer)) return 'ask';
    const unknown = buffer.kind === 'query' && this.mayBeSecret(buffer) && !this.peerOf(buffer) && !this.lookedUp(buffer);
    return unknown ? 'ask' : 'plain';
  }

  private lookedUp(buffer: Buffer): boolean {
    const nick = this.client.fold(buffer.name.peek());
    return this.looked.has(nick) && !(this.keysUnasked.has(nick) && this.available(buffer));
  }

  /** Whether a direct conversation can be an encrypted one: here, or because
   * others are, also while this browser cannot encrypt. */
  private mayBeSecret(buffer: Buffer): boolean {
    return this.available(buffer) || (this.client.has('labeled-response') && Object.entries(this.memory().places).some(([place, on]) => on === true && place.startsWith('@')));
  }

  /** Find out the account behind the nick of a direct conversation. */
  settle(buffer: Buffer): Promise<string | undefined> {
    const known = this.peerOf(buffer);
    if (known || buffer.kind !== 'query') return Promise.resolve(known);
    const nick = this.client.fold(buffer.name.peek());
    let lookup = this.lookups.get(nick);
    if (!lookup) {
      lookup = this.client.request('WHOIS', [buffer.name.peek()], {}, { quiet: true, timeoutMs: 8000 }).then(async (answer) => {
        // (Asked on a connection that is gone.)
        if (this.lookups.get(nick) !== lookup) return this.settle(buffer);
        let account = answer.find((m) => m.command === '330')?.params[2];
        // (No answer is not the same as nobody.)
        if (!answer.some((m) => ['311', '318', '401'].includes(m.command))) throw new Unsendable(t('crypt.undecided'));
        // Nobody is there, but there is an account of that name with keys:
        // the server keeps the message for it.
        if (!answer.some((m) => m.command === '311') && (await this.isAccount(buffer, nick))) account = nick;
        if (this.lookups.get(nick) !== lookup) return this.settle(buffer);
        this.looked.set(nick, account && this.client.fold(account));
        if (this.available(buffer)) this.keysUnasked.delete(nick);
        else this.keysUnasked.add(nick);
        this.version.value++;
        return this.peerOf(buffer);
      });
      const over = () => {
        if (this.lookups.get(nick) === lookup) this.lookups.delete(nick);
      };
      lookup.then(over, over);
      this.lookups.set(nick, lookup);
    }
    return lookup;
  }

  /** Whether encrypted messages can be for an account called `nick`. */
  private async isAccount(buffer: Buffer, nick: string): Promise<boolean> {
    if (this.memory().places[placeKey(dmPlace(this.owner(), nick))] !== undefined) return true;
    // (Turned off since, the server does not know the question.)
    if (!this.available(buffer)) return false;
    if (!(await this.running())) {
      // (It is still starting: that says nothing about the other one.)
      if (this.available(buffer)) throw new Unsendable(t('crypt.undecided'));
      return false;
    }
    return !!(await this.loaded?.directory.devices([nick]))?.get(nick)?.length;
  }

  /** The user turns encryption on or off. */
  async turn(buffer: Buffer, on: boolean): Promise<void> {
    if (buffer.kind === 'query') {
      this.looked.delete(this.client.fold(buffer.name.peek()));
      await this.settle(buffer);
    }
    const place = this.place(buffer);
    if (place) this.mark(buffer, place, on);
    else if (on) throw new Unsendable(t('crypt.noAccount', { nick: buffer.name.peek() }));
    this.early.delete(buffer);
    this.version.value++;
  }

  private mark(buffer: Buffer, place: Place, on: boolean): void {
    const memory = this.memory();
    memory.places[placeKey(place)] = on || Date.now();
    const peer = buffer.kind === 'query' ? this.peerOf(buffer) : undefined;
    if (on && peer) memory.peers[this.client.fold(buffer.name.peek())] = peer;
    this.remember(memory);
    void this.engine?.setEncrypts(place, on).catch(() => undefined);
  }

  /** Somebody writes encrypted here: so do we from now on. */
  noticed(buffer: Buffer, line: { nick: string; account?: string; time: number }): void {
    const { nick, account, time } = line;
    // Who writes first tells which account the nick is.
    const folded = this.client.fold(nick);
    if (buffer.kind === 'query' && account && folded === this.client.fold(buffer.name.peek())) this.looked.set(folded, this.client.fold(account));
    const place = this.place(buffer);
    // (A guest can still write where encryption is not required.)
    if (this.policy.peek() === 'off' || ['off', 'guest'].includes(this.status.peek())) return;
    if (!place) {
      this.early.add(buffer);
      this.version.value++;
      void this.settle(buffer).then((known) => {
        if (known && this.early.delete(buffer)) this.noticed(buffer, line);
      }, () => undefined);
      return;
    }
    const now = this.memory().places[placeKey(place)];
    if (now === true || (now !== undefined && time <= now)) return;
    this.mark(buffer, place, true);
  }

  /** A nick or channel has another name now. */
  renamed(buffer: Buffer, from: string, to: string): void {
    const memory = this.memory();
    const [before, after] = [this.client.fold(from), this.client.fold(to)];
    if (before === after) return;
    if (buffer.kind === 'channel') {
      // (An answer about the old name says nothing.)
      this.moved(buffer);
      const on = memory.places[before];
      if (on === undefined) return;
      memory.places[after] = on;
      memory.names[after] = [...new Set([before, ...(memory.names[before] ?? []), ...(memory.names[after] ?? [])])].slice(0, 8);
    } else {
      const peer = memory.peers[before];
      if (!peer) return;
      memory.peers[after] = peer;
      delete memory.peers[before];
    }
    this.remember(memory);
  }

  // ----- messages ----------------------------------------------------------------

  /** Run `task` after what was asked before. */
  private queue<T>(task: () => Promise<T>): Promise<T> {
    const run = this.chain.then(task);
    this.chain = run.catch(() => undefined);
    return run;
  }

  /** Once everything asked so far is done. */
  idle(): Promise<void> {
    return this.queue(() => Promise.resolve());
  }

  /** The engine once it has started; null if it will not. */
  private async running(): Promise<Engine | null> {
    if (this.starting) await Promise.race([this.starting, new Promise((resolve) => setTimeout(resolve, START_MS))]);
    return this.engine;
  }

  /** Read these messages of `buffer`, in their order. `live`: they come in
   * now, and a missing key may be on its way. */
  open(buffer: Buffer, lines: readonly Sealed[], live = false): Promise<{ crypt: Crypt; content?: Content }[]> {
    return this.queue(async () => {
      const engine = await this.running();
      const results: { crypt: Crypt; content?: Content }[] = [];
      const how = { fetched: !live, failing: false };
      for (const line of lines) results.push(engine ? await this.openLine(engine, buffer, line, how) : { crypt: { value: line.value, state: 'unknown' } });
      if (how.failing) this.readAgain();
      else if (engine && lines.length) this.rereadMs = REREAD_MS;
      return results;
    });
  }

  /** Read one message. `how.fetched`: the mailbox was asked for what may be
   * missing. Sets `how.failing` if it is not the message's fault. */
  private async openLine(engine: Engine, buffer: Buffer, line: Sealed, how: { fetched: boolean; failing: boolean }): Promise<{ crypt: Crypt; content?: Content }> {
    const { value, nick, time, msgid } = line;
    const account = line.account && this.client.fold(line.account);
    const at = { account, to: this.fits(buffer, line), ...(msgid ? { id: msgid } : {}), time, nick };
    let failed = false;
    const read = async (): Promise<Opened> => {
      try {
        failed = false;
        return await engine.open(value, at);
      } catch (err) {
        // It stays, to be read later.
        console.warn('Could not read an encrypted message', err);
        failed = true;
        return { ok: false, reason: 'unknown' };
      }
    };
    let result = await read();
    if (!result.ok && result.reason === 'unknown' && !how.fetched) {
      // The handshake went out before the message: it is in the mailbox.
      how.fetched = true;
      await engine.receive().catch(() => undefined);
      result = await read();
    }
    how.failing ||= failed;
    if (result.ok) {
      const stranger = line.account !== undefined && this.isStranger(buffer, nick, line.account);
      return { content: result.content, crypt: { value, state: 'open', trust: stranger ? 'changed' : result.trust } };
    }
    const { reason, group } = result;
    if (reason === 'unknown' && group && account && Date.now() - time < FRESH_MS) void engine.askAgain(account, group).catch(() => undefined);
    return { crypt: { value, state: reason, ...(group ? { group } : {}) } };
  }

  /** The server's history of `buffer` has the messages `ids` and no others
   * after `from` up to `until`. That says nothing about messages of other
   * conversations; of an unknown one, no message is known to be missing. */
  forgetOthers(buffer: Buffer, ids: ReadonlySet<string>, from: number, until: number): void {
    void this.queue(async () => {
      const engine = await this.running();
      await engine?.forgetOthers(({ content }) => this.holds(buffer, content.to), ids, from, until);
    }).catch((err: unknown) => console.warn('Could not look for deleted messages', err));
  }

  /** The storage failed: try again in a while, and less often each time. */
  private readAgain(): void {
    if (this.rereading !== undefined || this.ended) return;
    this.rereading = setTimeout(() => {
      this.rereading = undefined;
      if (!this.ended) this.host.unlock(null);
    }, this.rereadMs);
    (this.rereading as { unref?: () => void }).unref?.();
    this.rereadMs = Math.min(this.rereadMs * 2, REREAD_MAX_MS);
  }

  private isStranger(buffer: Buffer, nick: string, account: string): boolean {
    if (buffer.kind !== 'query' || this.client.fold(nick) !== this.client.fold(buffer.name.peek())) return false;
    const known = this.memory().peers[this.client.fold(nick)];
    return known !== undefined && known !== this.client.fold(account);
  }

  /** Whether `to` is this very conversation, whoever wrote. */
  private holds(buffer: Buffer, to: Place): boolean {
    if (buffer.kind === 'channel') return this.fits(buffer, {})(to);
    const place = this.place(buffer);
    return place !== null && samePlace(to, place);
  }

  /** Whether a message that names `to` belongs into this conversation. */
  private fits(buffer: Buffer, line: { account?: string }): (to: Place) => boolean {
    if (buffer.kind === 'channel') {
      const name = this.client.fold(buffer.name.peek());
      const former = this.memory().names[name] ?? [];
      return (to) => to === name || (typeof to === 'string' && former.includes(to));
    }
    const me = this.owner();
    const sender = this.client.fold(line.account ?? '');
    const peer = sender === me ? this.peerOf(buffer) : sender;
    return (to) => (peer ? samePlace(to, dmPlace(me, peer)) : Array.isArray(to) && to.includes(me));
  }

  /** Encrypt `parts` for `buffer`, one message each, and hand them to
   * `send` in order, with the name the conversation has then. Throws
   * `Unsendable` rather than letting anything go out readable. */
  seal(buffer: Buffer, parts: readonly Omit<Content, 'to'>[], send: (value: string, target: string, index: number) => boolean): Promise<void> {
    return this.queue(async () => {
      try {
        const engine = await this.running();
        const status = this.status.peek();
        if (!this.available(buffer)) throw new Unsendable(t(`crypt.not.${status === 'guest' || status === 'failed' || status === 'closed' ? status : 'off'}`));
        if (!engine) throw new Unsendable(t('crypt.not.starting'));
        if (engine.status !== 'ready') throw new Unsendable(t(`crypt.not.${engine.status}`));
        for (let i = 0; i < parts.length; ) {
          await this.settle(buffer);
          const nick = buffer.name.peek();
          const stranger = this.stranger(buffer);
          if (stranger) throw new Unsendable(t('crypt.stranger', { nick, account: stranger }));
          const place = this.place(buffer);
          if (!place) throw new Unsendable(t('crypt.noAccount', { nick }));
          const accounts = await this.audience(buffer);
          for (; i < parts.length; i++) {
            const value = await engine.seal({ to: place, ...parts[i]! }, accounts, buffer.kind === 'query');
            // It has another name meanwhile: encrypted for that one, then.
            if (buffer.name.peek() !== nick) break;
            if (!send(value, nick, i)) return;
          }
        }
        this.noticed(buffer, { nick: this.client.nick.peek(), time: Date.now() });
        if (buffer.kind === 'query') this.keepPeer(buffer);
      } catch (err) {
        throw this.explained(err, buffer);
      }
    });
  }

  private keepPeer(buffer: Buffer): void {
    const nick = this.client.fold(buffer.name.peek());
    const memory = this.memory();
    const peer = this.peerOf(buffer);
    if (!peer || memory.peers[nick]) return;
    memory.peers[nick] = peer;
    this.remember(memory);
  }

  private explained(err: unknown, buffer: Buffer): Unsendable {
    if (err instanceof Unsendable) return err;
    console.warn('Could not encrypt a message', err);
    const { reason, account = '' } = err as Partial<SealError>;
    if (reason === 'changed' || reason === 'nobody') return new Unsendable(t(`crypt.${reason}`, { account }));
    if (reason === 'too-many') return new Unsendable(t('crypt.tooMany', { channel: buffer.name.peek() }));
    return new Unsendable(t('crypt.not.error'));
  }

  /** The accounts that are to read messages in `buffer`. */
  private async audience(buffer: Buffer): Promise<string[]> {
    if (buffer.kind === 'query') return [this.peerOf(buffer)].filter((a) => a !== undefined);
    const members = () => [...buffer.members.peek().values()].filter((m) => this.client.fold(m.nick) !== this.client.fold(this.client.nick.peek()));
    if (members().some((m) => m.account === undefined)) await this.host.learnAccounts(buffer);
    return [...new Set(members().flatMap((m) => (m.account ? [this.client.fold(m.account)] : [])))];
  }

  /** Who can read what is written here, for the user to see; `without`:
   * nicks of members that have no account. */
  async readers(buffer: Buffer): Promise<{ readers: Reader[]; without: string[] }> {
    const { engine } = this;
    if (!engine || engine.status !== 'ready') return { readers: [], without: [] };
    if (buffer.kind === 'query') await this.settle(buffer);
    const accounts = await this.audience(buffer);
    const without = buffer.kind === 'query' ? [] : [...buffer.members.peek().values()].filter((m) => !m.account && this.client.fold(m.nick) !== this.client.fold(this.client.nick.peek())).map((m) => m.nick);
    return { readers: await engine.readers(accounts), without };
  }

  /** Search what was decrypted in this browser: the server has only the
   * ciphertext. */
  async search(words: readonly string[], from: string | undefined, where: Buffer | undefined, limit: number): Promise<{ name: string; kept: Kept }[]> {
    const place = where && this.place(where);
    if (!this.engine || (where && !place)) return [];
    const places = place && [place, ...(typeof place === 'string' ? this.formerNames(place) : [])];
    const found = await this.engine.search(words, { ...(places ? { to: places } : {}), ...(from ? { nick: from } : {}) }, limit);
    return found.map((kept) => ({ name: this.nameOf(kept.content.to), kept }));
  }

  private channel(folded: string): Buffer | undefined {
    return this.host.buffers.peek().find((b) => b.kind === 'channel' && this.client.fold(b.name.peek()) === folded);
  }

  /** The names a channel had before, but for those another one has now. */
  private formerNames(folded: string): string[] {
    return (this.memory().names[folded] ?? []).filter((name) => name !== folded && !this.channel(name));
  }

  /** The conversation `place` is shown as. */
  private nameOf(place: Place): string {
    if (typeof place === 'string') {
      const renamed = () => this.host.buffers.peek().find((b) => b.kind === 'channel' && this.formerNames(this.client.fold(b.name.peek())).includes(place));
      return (this.channel(place) ?? renamed())?.name.peek() ?? place;
    }
    const me = this.owner();
    const other = place.find((a) => a !== me) ?? me;
    return this.host.buffers.peek().find((b) => b.kind === 'query' && this.peerOf(b) === other)?.name.peek() ?? other;
  }

  /** The message `id` was deleted. (In its turn: it may only now be
   * decrypted, and kept.) */
  forget(id: string): void {
    void this.queue(async () => (await this.running())?.forget(id)).catch(() => undefined);
  }

  /** Delete the keys of this device, and what it decrypted (logout). It is
   * taken off the account, too, unless that is gone (`remote`). False if the
   * browser did not delete them (yet): the next page goes on with it. */
  async leave(remote = true): Promise<boolean> {
    this.ended = true;
    const { engine } = this;
    const account = this.owner();
    this.engine = null;
    const name = account && this.storeName(account);
    if (name) dropLater(name);
    const gone = async () => {
      // (One that is loaded only now would make its store anew.)
      if (!engine) await this.starting;
      const running = engine ?? this.engine;
      this.engine = null;
      if (running) await running.leave(remote);
      else if (name) await dropDatabase(name);
      return true;
    };
    const late = new Promise<boolean>((resolve) => setTimeout(() => resolve(false), LEAVE_MS));
    return Promise.race([gone(), late]).catch((err: unknown) => {
      console.warn('The encryption keys were not deleted', err);
      return false;
    });
  }
}

/** Forget what conversations are encrypted (logout). */
export const forgetEncryption = (): boolean => write(KEY, undefined);

/** Whether a line may be shown as a message of its sender. */
export const readable = (line: Line): boolean => !line.crypt || line.crypt.state === 'open';
