/**
 * The device's side of message encryption: its keys, whom it trusts, the
 * groups it sends in and those it reads. It knows nothing of IRC or of the
 * page: `Directory` is the server, `Store` the browser's database.
 *
 * Every device sends in groups of its own, one per conversation, with all
 * devices that may read there. When those change, and after a while in any
 * case, it makes a new group with fresh keys: who left cannot read on, and
 * neither can somebody who once got hold of a device's keys.
 */

import { fromBase64Url, toBase64Url } from '../filecrypt';
import { type AccountKey, type Credential, accountKey, approvalCode, approvalMac, certify, codeMatches, newAccountKey, newApprovalSecret, publishedKey, readCode, readPublishedKey, safetyNumber } from './identity';
import { MAX_MESSAGES, type Member, type Mls } from './mls';
import { type Change, type Store, StoreError, alone } from './store';
import { type Content, type Note, type Place, type Shared, decodeContent, decodeLetter, decodeNote, encodeContent, encodeLetter, encodeNote, fromTagValue, placeKey, samePlace, tagValue } from './wire';

/** A device as the directory lists it. */
export interface Listed {
  device: string;
  /** Its published identity key. */
  key: string;
}

export interface Bundle {
  identity_key: string;
  /** The last-resort key package. */
  signed_prekey: string;
  signature: string;
  /** One-time key packages; at most one when fetched. */
  prekeys: string[];
}

export interface Letter {
  id: string;
  /** The (folded) account that sent it. */
  sender: string;
  data: string;
}

/** The server's key directory and mailbox. */
export interface Directory {
  /** The devices of each account (all of them have an entry). */
  devices(accounts: readonly string[]): Promise<Map<string, Listed[]>>;
  fetch(account: string, device: string): Promise<Bundle | null>;
  publish(device: string, bundle: Bundle): Promise<void>;
  addPrekeys(device: string, keys: readonly string[]): Promise<void>;
  remove(device: string): Promise<void>;
  /** Put a letter in the mailbox of `to` (`account/device`). */
  send(to: readonly string[], letter: string): Promise<void>;
  mail(device: string): Promise<{ letters: Letter[]; more: boolean; prekeys: number }>;
  acknowledge(device: string, ids: readonly string[]): Promise<void>;
}

/** - `ready`: approved, can read and write;
 * - `pending`: waits for another device of the account to approve it;
 * - `removed`: taken off the account on another device. */
export type Status = 'starting' | 'ready' | 'pending' | 'removed';

/** Why a message cannot be encrypted. */
export type Refusal = 'not-ready' | 'changed' | 'nobody' | 'too-many';
export class SealError extends Error {
  constructor(
    readonly reason: Refusal,
    readonly account = '',
  ) {
    super(reason);
  }
}

/** Whether the sender's key is the one known for the account. */
export type Trust = 'verified' | 'known' | 'changed';

export type Opened =
  | { ok: true; content: Content; account: string; device: string; trust: Trust }
  /** `unknown`: no key for it (yet). `foreign`: not from who sent it, or not
   * for this conversation. `replay`: seen before as another message. */
  | { ok: false; reason: 'unknown' | 'foreign' | 'replay' | 'broken'; group?: string };

export interface Reader {
  account: string;
  /** `none`: no device that can read. `changed`: another key than before. */
  trust: Trust | 'none' | 'new';
  devices: number;
}

export interface OwnDevice {
  device: string;
  name: string;
  state: 'this' | 'approved' | 'pending' | 'foreign';
}

/** A message as it was decrypted (or sent) here. */
export interface Kept {
  content: Content;
  account: string;
  device: string;
  key: string;
  id?: string;
  time: number;
  nick?: string;
  /** Decrypted, but not something this client understands. */
  bad?: true;
}

interface Me {
  account: string;
  device: string;
  sign: string;
  pub: string;
  key: AccountKey | null;
  cert: string;
  /** Part of the approval code, while pending. */
  secret?: string;
  wrongCodes?: number;
  published?: boolean;
  rotated?: number;
}

interface Pin {
  key: string;
  verified: boolean;
  at: number;
}

interface Sending {
  group: string;
  members: string;
  count: number;
  made: number;
  /** Members (`account/device`) that are not in it: their published keys
   * could not be used when they were last asked for (`tried`). */
  left?: string[];
  tried?: number;
}

interface GroupMeta {
  account: string;
  device: string;
  /** The account key that certified the device. */
  key: string;
  made: number;
}

interface PackageMeta {
  made: number;
  once: boolean;
  retired?: number;
}

const HOUR = 3_600_000;
const DAY = 24 * HOUR;
/** A sending group is replaced after this long. */
const GROUP_AGE = DAY;
/** Published keys are replaced after this long. */
const KEY_AGE = DAY;
/** How long the private part of a replaced key is kept, for handshakes that
 * are still on their way. */
const KEY_GRACE = 2 * DAY;
/** Groups are kept this long for messages read late: the server's mailbox
 * keeps handshakes for 30 days. */
const READ_AGE = 45 * DAY;
const ONE_TIME_KEYS = 20;
const FEW_KEYS = 8;
/** Devices one message can be encrypted to. */
export const MAX_DEVICES = 80;
/** Decrypted messages kept on this device. */
const MAX_KEPT = 20_000;
/** Wrong approvals before a new device shows another code. */
const MAX_WRONG = 3;
/** How long a logout waits for the server to take the device away. */
const LEAVE_MS = 5000;
/** A handshake that could not be asked for again is not tried sooner. */
const ASK_AGAIN_MS = 60_000;
/** Devices whose keys were of no use are not asked for theirs sooner. */
const LEFT_MS = 10 * 60_000;
/** Bundles fetched at the same time. */
const PARALLEL = 8;

export interface EngineOptions {
  account: string;
  /** What this browser calls itself, as part of the device's id. */
  label?: string;
  now?: () => number;
  /** Something the user may see changed. */
  changed?: () => void;
  /** Groups that were joined: messages in them can be read now. */
  joined?: (groups: readonly string[]) => void;
}

export class Engine {
  status: Status = 'starting';
  private readonly lock: string;
  private readonly now: () => number;
  private receiving: Promise<void> | null = null;
  private again = false;
  /** Until when these groups are not asked for again. */
  private readonly renewed = new Map<string, number>();
  /** Accounts that published keys which were not looked at yet. */
  private readonly fresh = new Set<string>();

  constructor(
    readonly mls: Mls,
    readonly store: Store,
    private readonly directory: Directory,
    private readonly options: EngineOptions,
  ) {
    this.lock = `ferrix-e2ee ${options.account}`;
    this.now = options.now ?? Date.now;
  }

  private alone<T>(task: () => Promise<T>): Promise<T> {
    return alone(this.lock, task);
  }

  private async me(): Promise<Me> {
    const me = await this.store.get<Me>('me');
    if (!me) throw new SealError('not-ready');
    return me;
  }

  // ----- this device -------------------------------------------------------

  /** Find out where this device stands, and publish its keys. */
  async start(): Promise<void> {
    await this.alone(async () => {
      const { account } = this.options;
      const listed = (await this.directory.devices([account])).get(account) ?? [];
      const approved = listed.map((d) => ({ device: d.device, ...readPublishedKey(d.key) })).filter((d) => !d.pending);
      let me = await this.store.get<Me>('me');
      const sameKey = approved.filter((d) => d.key === me?.key?.pub);
      if (me?.key && approved.length && !sameKey.length) me = undefined; // The account started over elsewhere.
      if (!me) {
        me = await this.newDevice(approved.length ? null : newAccountKey());
        await this.store.write([['me', me], ...(await this.forgetGroups())]);
      }
      const here = listed.some((d) => d.device === me.device);
      // (A server that lost everything is no reason to give up.)
      if (!here && me.published && approved.length) {
        this.status = 'removed';
        return;
      }
      if (!here || !me.published) await this.publish(me);
      this.status = me.key ? 'ready' : 'pending';
      await this.prune();
    });
    this.options.changed?.();
    if (this.status !== 'removed') await this.receive();
  }

  private async newDevice(key: AccountKey | null): Promise<Me> {
    const { account, label = 'web' } = this.options;
    const pair = await this.mls.deviceKey();
    const device = `${label.replace(/[^A-Za-z0-9-]/g, '').slice(0, 40)}-${toBase64Url(crypto.getRandomValues(new Uint8Array(6)))}`;
    return {
      account,
      device,
      sign: toBase64Url(pair.signKey),
      pub: toBase64Url(pair.publicKey),
      key,
      cert: key ? certify(key, account, device, pair.publicKey) : 'none',
      ...(key ? {} : { secret: toBase64Url(newApprovalSecret()) }),
    };
  }

  private credential(me: Me): Credential {
    const { account, device, cert } = me;
    return me.key ? { account, device, key: me.key.pub, cert } : { account, device, key: me.pub, cert, pending: true };
  }

  private deviceKey(me: Me) {
    return { signKey: fromBase64Url(me.sign), publicKey: fromBase64Url(me.pub) };
  }

  /** Publish fresh keys in place of all there were. */
  private async publish(me: Me): Promise<void> {
    const now = this.now();
    const changes: Change[] = [];
    for (const [key, meta] of await this.store.list<PackageMeta>('kpm/')) if (!meta.retired) changes.push([key, { ...meta, retired: now }]);
    const { keys, changes: fresh } = await this.newPackages(me, ONE_TIME_KEYS + 1);
    await this.store.write([...changes, ...fresh]);
    const [last = '', ...once] = keys;
    await this.directory.publish(me.device, { identity_key: publishedKey(this.credential(me)), signed_prekey: last, signature: me.key ? me.cert : me.pub, prekeys: once });
    Object.assign(me, { published: true, rotated: now });
    await this.store.write([['me', me]]);
  }

  /** Key packages (the first one for repeated use, unless `once`). */
  private async newPackages(me: Me, count: number, once = false): Promise<{ keys: string[]; changes: Change[] }> {
    const keys: string[] = [];
    const changes: Change[] = [];
    for (let i = 0; i < count; i++) {
      const kp = await this.mls.keyPackage(this.credential(me), this.deviceKey(me));
      keys.push(toBase64Url(kp.public));
      changes.push([`kp/${kp.ref}`, kp.secret], [`kpm/${kp.ref}`, { made: this.now(), once: once || i > 0 } satisfies PackageMeta]);
    }
    return { keys, changes };
  }

  /** Replace old keys, and add one-time keys when few are left. */
  private async maintain(left: number): Promise<void> {
    const me = await this.me();
    if (!me.published || this.now() - (me.rotated ?? 0) >= KEY_AGE) {
      await this.publish(me);
      if (me.key) this.status = 'ready';
      await this.prune();
    } else if (left < FEW_KEYS) {
      const { keys, changes } = await this.newPackages(me, ONE_TIME_KEYS - left, true);
      await this.store.write(changes);
      await this.directory.addPrekeys(me.device, keys);
    }
  }

  /** Look after the keys of a device that stays connected. */
  async tend(): Promise<void> {
    if (this.status === 'ready' || this.status === 'pending') await this.receive();
  }

  private async prune(): Promise<void> {
    const now = this.now();
    if (now - ((await this.store.get<number>('pruned')) ?? 0) < DAY) return;
    const changes: Change[] = [['pruned', now]];
    for (const [key, meta] of await this.store.list<PackageMeta>('kpm/')) {
      if (meta.retired && now - meta.retired > KEY_GRACE) changes.push([key, undefined], [key.replace('kpm/', 'kp/'), undefined]);
    }
    for (const [key, meta] of await this.store.list<GroupMeta>('g/')) {
      if (now - meta.made > READ_AGE) changes.push([key, undefined], [key.replace('g/', 's/'), undefined]);
    }
    const kept = await this.store.list<Kept>('m/');
    kept.sort((a, b) => a[1].time - b[1].time);
    for (const [key, { id }] of kept.slice(0, Math.max(0, kept.length - MAX_KEPT))) changes.push([key, undefined], ...(id ? [[`i/${id}`, undefined] as Change] : []));
    await this.store.write(changes);
  }

  /** The groups this device sends in end. */
  private async forgetGroups(): Promise<Change[]> {
    return (await this.store.list<Sending>('send/')).flatMap(([key, { group }]): Change[] => [[key, undefined], [`s/${group}`, undefined]]);
  }

  /** The code a pending device shows. */
  async code(): Promise<string> {
    const me = await this.store.get<Me>('me');
    return me?.secret ? approvalCode(me.pub, fromBase64Url(me.secret)) : '';
  }

  /** Start over: a new key for the account, with this as its only device.
   * Who knows the old key is warned. */
  async reset(): Promise<void> {
    await this.alone(async () => {
      const { account } = this.options;
      const me = await this.newDevice(newAccountKey());
      await this.store.write([['me', me], ...(await this.forgetGroups())]);
      await this.publish(me);
      const listed = (await this.directory.devices([account])).get(account) ?? [];
      for (const { device } of listed) if (device !== me.device) await this.directory.remove(device);
      this.status = 'ready';
    });
    this.options.changed?.();
  }

  /** Set this device up again after it was removed elsewhere. */
  async rejoin(): Promise<void> {
    await this.alone(async () => this.store.write([['me', undefined], ...(await this.forgetGroups())]));
    await this.start();
  }

  /** Forget everything here, and take this device off the account unless
   * that is gone (`remote`). What is here goes whatever the server does. */
  async leave(remote = true): Promise<void> {
    const me = await this.store.get<Me>('me').catch(() => undefined);
    const removed = remote && me?.published && this.status !== 'removed' ? this.directory.remove(me.device).catch(() => undefined) : undefined;
    try {
      await this.store.destroy();
    } finally {
      if (removed) await Promise.race([removed, new Promise((resolve) => setTimeout(resolve, LEAVE_MS))]);
    }
  }

  // ----- the account's devices ----------------------------------------------

  async ownDevices(): Promise<OwnDevice[]> {
    const { account } = this.options;
    const me = await this.me();
    const listed = (await this.directory.devices([account])).get(account) ?? [];
    return Promise.all(
      listed.map(async (d): Promise<OwnDevice> => {
        const { key, pending } = readPublishedKey(d.key);
        const name = (await this.store.get<string>(`name/${d.device}`)) ?? d.device;
        return { device: d.device, name, state: d.device === me.device ? 'this' : pending ? 'pending' : key === me.key?.pub ? 'approved' : 'foreign' };
      }),
    );
  }

  /** Give a new device the account key. False if `typed` is not its code. */
  async approve(device: string, typed: string): Promise<boolean> {
    return this.alone(async () => {
      const me = await this.me();
      if (!me.key) throw new SealError('not-ready');
      const code = readCode(typed);
      const member = await this.member(me.account, device, null);
      if (!member?.credential.pending || !(await codeMatches(code, member.credential.key))) return false;
      const note: Note = { note: 'approve', key: me.key.secret, mac: await approvalMac(code, me.key.pub, member.credential.key), sync: await this.shared() };
      if (!(await this.direct(me, [member], note))) throw new SealError('nobody', me.account);
      return true;
    });
  }

  async removeDevice(device: string): Promise<void> {
    await this.directory.remove(device);
    this.options.changed?.();
  }

  /** Name a device; the account's other devices learn it, the server not. */
  async rename(device: string, name: string): Promise<void> {
    await this.alone(async () => {
      await this.store.write([[`name/${device}`, name.trim().slice(0, 60) || undefined]]);
      await this.share();
    });
    this.options.changed?.();
  }

  private async shared(): Promise<Shared> {
    const all = async <T>(prefix: string) => Object.fromEntries((await this.store.list<T>(prefix)).map(([key, value]) => [key.slice(prefix.length), value]));
    return { pins: await all<Pin>('pin/'), names: await all<string>('name/'), places: await all<boolean>('place/') };
  }

  /** Tell the account's other devices what this one knows. */
  private async share(): Promise<void> {
    const me = await this.me();
    if (!me.key) return;
    const { members } = await this.roster(me, []);
    if (!members.length) return;
    const found = await this.packages(members.map((m) => ({ ...m, key: me.key!.pub })));
    if (found.length) await this.direct(me, found, { note: 'sync', sync: await this.shared() });
  }

  private async merge(sync: Shared): Promise<Change[]> {
    const changes: Change[] = [];
    for (const [account, pin] of Object.entries(sync?.pins ?? {})) {
      const mine = await this.store.get<Pin>(`pin/${account}`);
      // What the user decided last counts; a key only seen does not
      // replace another one.
      if (typeof pin?.key !== 'string' || (mine && !(pin.at > mine.at && (pin.verified || pin.key === mine.key)))) continue;
      changes.push([`pin/${account}`, { key: pin.key, verified: pin.verified === true, at: Math.min(Number(pin.at) || 0, this.now()) } satisfies Pin]);
    }
    for (const [device, name] of Object.entries(sync?.names ?? {})) if (typeof name === 'string') changes.push([`name/${device}`, name.slice(0, 60)]);
    // Encryption is only ever turned on this way.
    for (const [place, on] of Object.entries(sync?.places ?? {})) if (on === true && (await this.store.get(`place/${place}`)) === undefined) changes.push([`place/${place}`, true]);
    return changes;
  }

  // ----- letters between devices --------------------------------------------

  /** Send `note` to these devices, in a group used once. False if none of
   * them can get it. */
  private async direct(me: Me, members: readonly Member[], note: Note): Promise<boolean> {
    const group = await this.mls.createGroup(this.credential(me), this.deviceKey(me), members);
    if (!group.welcome) return false;
    const { message } = await this.mls.seal(group.state, encodeNote(note));
    await this.directory.send(group.admitted.map(nameOf), encodeLetter(group.welcome, message));
    return true;
  }

  /** Fetch what waits for this device. Calls while one runs share a next. */
  receive(): Promise<void> {
    if (this.receiving) {
      this.again = true;
      return this.receiving;
    }
    this.receiving = (async () => {
      try {
        do {
          this.again = false;
          await this.readMail();
        } while (this.again);
      } finally {
        this.receiving = null;
      }
    })();
    return this.receiving;
  }

  private async readMail(): Promise<void> {
    const before = this.status;
    const joined: string[] = [];
    let changed = false;
    try {
      for (;;) {
        const { device } = await this.me();
        const { letters, more, prekeys } = await this.directory.mail(device);
        const done: string[] = [];
        let broken: StoreError | undefined;
        for (const letter of letters) {
          try {
            const result = await this.alone(() => this.letter(letter));
            if (typeof result === 'string') joined.push(result);
            else changed ||= result;
          } catch (err) {
            if (err instanceof StoreError) {
              // The server keeps it: the store may work again later.
              broken = err;
              break;
            }
            // One that cannot be read now cannot be later.
            console.warn('An encryption handshake was not usable', err);
          }
          done.push(letter.id);
        }
        if (done.length) await this.directory.acknowledge(device, done);
        if (broken) throw broken;
        // (Another tab may have become another device meanwhile.)
        if (!more || !letters.length) {
          await this.alone(() => this.maintain(prekeys));
          break;
        }
      }
    } finally {
      // Also when something failed later: these are not told again.
      if (joined.length) this.options.joined?.(joined);
      if (changed || this.status !== before) this.options.changed?.();
    }
  }

  /** One letter: the group it lets this device into, or whether something
   * else changed. */
  private async letter(letter: Letter): Promise<string | boolean> {
    const read = decodeLetter(letter.data);
    if (!read) return false;
    const me = await this.me();
    let ref = '';
    let secret: Uint8Array | undefined;
    for (ref of this.mls.addressees(read.welcome)) if ((secret = await this.store.get<Uint8Array>(`kp/${ref}`))) break;
    if (!secret) return false; // Also when another tab was faster.
    const meta = await this.store.get<PackageMeta>(`kpm/${ref}`);
    const used: Change[] = meta?.once ? [[`kp/${ref}`, undefined], [`kpm/${ref}`, undefined]] : [];
    const { group, state, sender } = await this.mls.join(read.welcome, secret).catch(async (err: unknown) => {
      await this.store.write(used);
      throw err;
    });
    if (sender.pending || sender.account !== letter.sender || (await this.store.get(`g/${group}`))) {
      await this.store.write(used);
      return false;
    }
    const known: Change = [`g/${group}`, { account: sender.account, device: sender.device, key: sender.key, made: this.now() } satisfies GroupMeta];
    if (read.message) {
      // A key that is used once keeps the note from being read twice; with
      // the other one its group does. (Longer than a server has letters.)
      const finished = meta?.once ? used : [known];
      try {
        const note = decodeNote((await this.mls.open(state, read.message)).plaintext);
        const changed = note ? await this.note(me, sender, note) : false;
        await this.store.write(finished);
        return changed;
      } catch (err) {
        // (Its key stays while the note is to be read again.)
        if (!(err instanceof StoreError)) await this.store.write(finished);
        throw err;
      }
    }
    await this.store.write([...used, [`s/${group}`, state], known]);
    return group;
  }

  private async note(me: Me, sender: Credential, note: Note): Promise<boolean> {
    const own = sender.account === me.account;
    if (note.note === 'approve' && own && !me.key) return this.approved(me, sender, note);
    if (note.note === 'sync' && own && sender.key === me.key?.pub) {
      await this.store.write(await this.merge(note.sync));
      return true;
    }
    if (note.note === 'renew') {
      for (const [key, sending] of await this.store.list<Sending>('send/')) {
        if (sending.group === note.group && sending.members.split(' ').includes(`${sender.account}/${sender.device}`)) await this.store.write([[key, undefined], [`s/${sending.group}`, undefined]]);
      }
    }
    return false;
  }

  /** Another device gave this one the account key. (It is published by
   * `maintain`, which comes next, or when the connection is back.) */
  private async approved(me: Me, sender: Credential, note: Note & { note: 'approve' }): Promise<boolean> {
    const key = accountKey(note.key);
    const code = await approvalCode(me.pub, fromBase64Url(me.secret ?? ''));
    if (key.pub !== sender.key || note.mac !== (await approvalMac(code, key.pub, me.pub))) {
      const wrongCodes = (me.wrongCodes ?? 0) + 1;
      await this.store.write([['me', wrongCodes < MAX_WRONG ? { ...me, wrongCodes } : { ...me, wrongCodes: 0, secret: toBase64Url(newApprovalSecret()) }]]);
      return true;
    }
    const { secret: _, wrongCodes: _w, ...rest } = me;
    const now: Me = { ...rest, key, cert: certify(key, me.account, me.device, fromBase64Url(me.pub)), published: false };
    // Together: a letter read again finds all of it done, or nothing.
    await this.store.write([['me', now], ...(await this.merge(note.sync))]);
    return true;
  }

  // ----- whom to encrypt to --------------------------------------------------

  /** The devices of `accounts` and this one's others that may read, and the
   * accounts whose devices may not. */
  private async roster(me: Me, accounts: readonly string[]): Promise<{ members: { account: string; device: string; key: string }[]; readers: Reader[]; pins: Change[] }> {
    const others = [...new Set(accounts)].filter((a) => a !== me.account).sort();
    const lists = await this.directory.devices([...others, me.account]);
    const members: { account: string; device: string; key: string }[] = [];
    const readers: Reader[] = [];
    const pins: Change[] = [];
    for (const account of others) {
      const approved = (lists.get(account) ?? []).map((d) => ({ account, device: d.device, ...readPublishedKey(d.key) })).filter((d) => !d.pending);
      const keys = [...new Set(approved.map((d) => d.key))];
      const pin = await this.store.get<Pin>(`pin/${account}`);
      const known = pin?.key ?? keys[0];
      let trust: Reader['trust'] = pin ? (pin.verified ? 'verified' : 'known') : 'new';
      if (!approved.length) trust = 'none';
      // Any device with another key counts: a server that adds one must not
      // go unnoticed because the right ones are there, too.
      else if (keys.length > 1 || keys[0] !== known) trust = 'changed';
      if (trust === 'new') pins.push([`pin/${account}`, { key: keys[0]!, verified: false, at: this.now() } satisfies Pin]);
      readers.push({ account, trust, devices: approved.length });
      if (trust !== 'none' && trust !== 'changed') members.push(...approved);
    }
    for (const d of lists.get(me.account) ?? []) if (d.device !== me.device && d.key === me.key?.pub) members.push({ account: me.account, device: d.device, key: d.key });
    return { members, readers, pins };
  }

  /** Who of `accounts` can read, for the user to see. */
  async readers(accounts: readonly string[]): Promise<Reader[]> {
    return (await this.roster(await this.me(), accounts)).readers;
  }

  /** The keys of `account` for the user to compare: both parties see the
   * same number. Null if it has no (or no single) key. */
  async safetyNumber(account: string): Promise<{ number: string; key: string; verified: boolean; changed: boolean } | null> {
    const me = await this.me();
    const listed = (await this.directory.devices([account])).get(account) ?? [];
    const keys = [...new Set(listed.map((d) => readPublishedKey(d.key)).filter((d) => !d.pending).map((d) => d.key))];
    const pin = await this.store.get<Pin>(`pin/${account}`);
    const [key] = keys;
    if (!me.key || !key || keys.length > 1) return null;
    const changed = !!pin && pin.key !== key;
    return { number: await safetyNumber({ account: me.account, key: me.key.pub }, { account, key }), key, verified: !changed && !!pin?.verified, changed };
  }

  /** The user accepts `key` for `account`, compared (`verified`) or not. */
  async trust(account: string, key: string, verified: boolean): Promise<void> {
    await this.alone(async () => {
      await this.store.write([[`pin/${account}`, { key, verified, at: this.now() } satisfies Pin]]);
      await this.share();
    });
    this.options.changed?.();
  }

  /** The key known for `account`, and whether it was compared. */
  pinned(account: string): Promise<{ key: string; verified: boolean } | undefined> {
    return this.store.get<Pin>(`pin/${account}`);
  }

  private async member(account: string, device: string, key: string | null): Promise<Member | null> {
    const bundle = await this.directory.fetch(account, device);
    for (const text of bundle ? [...bundle.prekeys, bundle.signed_prekey] : []) {
      const member = this.mls.readPackage(fromBase64Url(text));
      if (member && member.credential.account === account && member.credential.device === device && (key === null || (!member.credential.pending && member.credential.key === key))) return member;
    }
    return null;
  }

  /** The key packages of these devices, as far as they are genuine. */
  private async packages(devices: readonly { account: string; device: string; key: string }[]): Promise<Member[]> {
    const found: Member[] = [];
    for (let i = 0; i < devices.length; i += PARALLEL) {
      const some = await Promise.all(devices.slice(i, i + PARALLEL).map((d) => this.member(d.account, d.device, d.key)));
      found.push(...some.filter((m) => m !== null));
    }
    return found;
  }

  // ----- conversations --------------------------------------------------------

  /** Whether the user (or a message) turned encryption on for `place`. */
  encrypts(place: Place): Promise<boolean | undefined> {
    return this.store.get<boolean>(`place/${placeKey(place)}`);
  }

  /** The encrypted conversations (`placeKey`). */
  async places(): Promise<string[]> {
    return (await this.store.list<boolean>('place/')).filter(([, on]) => on).map(([key]) => key.slice('place/'.length));
  }

  async setEncrypts(place: Place, on: boolean): Promise<void> {
    await this.store.write([[`place/${placeKey(place)}`, on]]);
    if (on) void this.alone(() => this.share()).catch(() => undefined);
  }

  /** Encrypt `content` for the devices of `accounts`. In a direct
   * conversation (`strict`) somebody whose key changed, or who has no keys,
   * is a reason not to send; in a channel they are left out. */
  async seal(content: Content, accounts: readonly string[], strict: boolean): Promise<string> {
    return this.alone(async () => {
      const me = await this.me();
      if (!me.key || this.status !== 'ready') throw new SealError('not-ready');
      const { members, readers, pins } = await this.roster(me, accounts);
      if (strict) {
        for (const { account, trust } of readers) {
          if (trust === 'changed') throw new SealError('changed', account);
          if (trust === 'none') throw new SealError('nobody', account);
        }
      }
      if (members.length > MAX_DEVICES) throw new SealError('too-many');
      await this.store.write(pins);
      const sending = await this.sendingGroup(me, content.to, members, strict);
      const state = await this.store.get<Uint8Array>(`s/${sending.group}`);
      if (!state) throw new Error('The group is gone');
      const sealed = await this.mls.seal(state, encodeContent(content));
      const value = tagValue(sealed.message);
      // Before anything is sent: a key must never be used twice.
      await this.store.write([
        [`s/${sending.group}`, sealed.state],
        [`send/${placeKey(content.to)}`, { ...sending, count: sending.count + 1 } satisfies Sending],
        [`m/${await digest(value)}`, { content, account: me.account, device: me.device, key: me.key.pub, time: this.now() } satisfies Kept],
      ]);
      return value;
    });
  }

  /** The server says that `account` published keys. */
  published(account: string): void {
    this.fresh.add(account);
  }

  /** Whether one of the members left out of `current` can be let in now. */
  private async lateMember(key: string, current: Sending, members: readonly { account: string; device: string; key: string }[]): Promise<boolean> {
    const left = members.filter((m) => current.left?.includes(`${m.account}/${m.device}`));
    if (!left.length || (this.now() - (current.tried ?? current.made) < LEFT_MS && !left.some((m) => this.fresh.has(m.account)))) return false;
    for (const { account } of left) this.fresh.delete(account);
    // (No answer is no reason to send nothing to the others.)
    if ((await this.packages(left).catch(() => [])).length) return true;
    current.tried = this.now();
    await this.store.write([[key, current]]);
    return false;
  }

  /** The group to send in: the one there is, or a new one. */
  private async sendingGroup(me: Me, place: Place, members: readonly { account: string; device: string; key: string }[], strict: boolean): Promise<Sending> {
    const key = `send/${placeKey(place)}`;
    const wanted = members.map((m) => `${m.account}/${m.device}`).sort().join(' ');
    const now = this.now();
    const current = await this.store.get<Sending>(key);
    if (current && current.members === wanted && current.count < MAX_MESSAGES && now - current.made < GROUP_AGE && !(await this.lateMember(key, current, members))) return current;
    for (const { account } of members) this.fresh.delete(account);
    const { group, state, welcome, admitted } = await this.mls.createGroup(this.credential(me), this.deviceKey(me), await this.packages(members));
    const left = strict && members.find((m) => m.account !== me.account && !admitted.some((p) => p.credential.account === m.account));
    if (left) throw new SealError('nobody', left.account);
    const names = new Set(admitted.map(nameOf));
    const out = members.map((m) => `${m.account}/${m.device}`).filter((name) => !names.has(name));
    const sending: Sending = { group, members: wanted, count: 0, made: now, ...(out.length ? { left: out } : {}) };
    // The handshake first: a message nobody has the keys for is lost.
    if (welcome) await this.directory.send(admitted.map(nameOf), encodeLetter(welcome));
    await this.store.write([[key, sending], [`s/${group}`, state], ...(current ? [[`s/${current.group}`, undefined] as Change] : [])]);
    return sending;
  }

  /** Decrypt a message, or find it among those decrypted before. `account`
   * is who the server says sent it, `to` the conversation it is shown in. */
  async open(value: string, at: { account: string | undefined; to: Place | ((to: Place) => boolean); id?: string | undefined; time: number; nick?: string | undefined }): Promise<Opened> {
    return this.alone(async () => {
      const key = `m/${await digest(value)}`;
      let kept = await this.store.get<Kept>(key);
      const belongs = ({ bad, account, content: { to } }: Kept) => !bad && account === at.account && (typeof at.to === 'function' ? at.to(to) : samePlace(to, at.to));
      // The message ID is its own once it stands where it belongs: shown
      // elsewhere before, it can still be read there.
      const named = (kept: Kept): Kept => (at.id && belongs(kept) ? { ...kept, id: at.id, time: at.time, ...(at.nick ? { nick: at.nick } : {}) } : kept);
      if (!kept) {
        const message = fromTagValue(value);
        const group = message && this.mls.groupOf(message);
        if (!group) return { ok: false, reason: 'broken' };
        const [state, meta] = await Promise.all([this.store.get<Uint8Array>(`s/${group}`), this.store.get<GroupMeta>(`g/${group}`)]);
        if (!state || !meta) return { ok: false, reason: 'unknown', group };
        let opened: { state: Uint8Array; plaintext: Uint8Array };
        try {
          opened = await this.mls.open(state, message);
        } catch {
          return { ok: false, reason: 'broken' };
        }
        const content = decodeContent(opened.plaintext);
        kept = named({
          content: content ?? { to: '' },
          account: meta.account,
          device: meta.device,
          key: meta.key,
          time: at.time,
          ...(content ? {} : { bad: true as const }),
        });
        // Together: the key is gone once the text is kept.
        await this.store.write([[key, kept], [`s/${group}`, opened.state], ...(kept.id ? [[`i/${kept.id}`, key] as Change] : [])]);
      } else if (kept.id && at.id && kept.id !== at.id) {
        return { ok: false, reason: 'replay' };
      } else if (!kept.id) {
        // One of this device's own, back from the server.
        kept = named(kept);
        if (kept.id) await this.store.write([[key, kept], [`i/${kept.id}`, key]]);
      }
      if (kept.bad) return { ok: false, reason: 'broken' };
      if (!belongs(kept)) return { ok: false, reason: 'foreign' };
      return { ok: true, content: kept.content, account: kept.account, device: kept.device, trust: await this.trustOf(kept) };
    });
  }

  /** The first key seen for an account counts, until the user says other. */
  private async trustOf({ account, key }: Kept): Promise<Trust> {
    const { account: own } = this.options;
    if (account === own) return key === (await this.me()).key?.pub ? 'verified' : 'changed';
    const pin = await this.store.get<Pin>(`pin/${account}`);
    if (!pin) {
      await this.store.write([[`pin/${account}`, { key, verified: false, at: this.now() } satisfies Pin]]);
      return 'known';
    }
    return pin.key !== key ? 'changed' : pin.verified ? 'verified' : 'known';
  }

  /** Ask the devices of `account` to start `group` anew: this device has no
   * keys for it. Once per group, or again after a while if nobody was
   * reached. */
  async askAgain(account: string, group: string): Promise<void> {
    if ((this.renewed.get(group) ?? 0) > this.now() || this.status !== 'ready') return;
    this.renewed.set(group, Infinity);
    let sent = false;
    try {
      sent = await this.alone(async () => {
        const me = await this.me();
        const { members } = await this.roster(me, [account]);
        const theirs = await this.packages(members.filter((m) => m.account === account));
        return theirs.length > 0 && this.direct(me, theirs, { note: 'renew', group });
      });
    } finally {
      if (!sent) this.renewed.set(group, this.now() + ASK_AGAIN_MS);
    }
  }

  // ----- what was decrypted here -----------------------------------------------

  /** A message was deleted: here, too. */
  async forget(id: string): Promise<void> {
    await this.alone(async () => {
      const key = await this.store.get<string>(`i/${id}`);
      if (key) await this.store.write([[key, undefined], [`i/${id}`, undefined]]);
    });
  }

  /** The server's history of a conversation has the messages `ids`, and no
   * others after `from` up to `until`: those kept here were deleted. Only if
   * it has one that is kept here; otherwise it is another history. */
  async forgetOthers(inPlace: (kept: Kept) => boolean, ids: ReadonlySet<string>, from: number, until: number): Promise<void> {
    await this.alone(async () => {
      const here = (await this.store.list<Kept>('m/')).filter(([, kept]) => kept.id && inPlace(kept));
      if (!here.some(([, { id }]) => ids.has(id!))) return;
      // (The page need not have the reactions.)
      const gone = here.filter(([, { id, time, content }]) => content.text !== undefined && time > from && time <= until && !ids.has(id!));
      if (gone.length) await this.store.write(gone.flatMap(([key, { id }]): Change[] => [[key, undefined], [`i/${id!}`, undefined]]));
    });
  }

  /** The newest messages that contain all of `words`. */
  async search(words: readonly string[], filter: { to?: readonly Place[]; nick?: string }, limit: number): Promise<Kept[]> {
    const wanted = words.map((w) => w.toLocaleLowerCase()).filter(Boolean);
    const found = (await this.store.list<Kept>('m/')).map(([, kept]) => kept).filter((kept) => {
      const text = kept.content.text?.toLocaleLowerCase();
      if (!text || kept.bad || !kept.id) return false;
      if (filter.to && !filter.to.some((place) => samePlace(kept.content.to, place))) return false;
      if (filter.nick && kept.nick?.toLowerCase() !== filter.nick.toLowerCase()) return false;
      return wanted.every((w) => text.includes(w));
    });
    return found.sort((a, b) => b.time - a.time).slice(0, limit);
  }
}

const nameOf = ({ credential }: Member): string => `${credential.account}/${credential.device}`;

async function digest(value: string): Promise<string> {
  return toBase64Url(new Uint8Array(await crypto.subtle.digest('SHA-256', new TextEncoder().encode(value))));
}
