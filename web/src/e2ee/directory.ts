/**
 * The server's key directory and mailbox (`KEYS`, see the command's
 * reference), as the engine wants them. Answers are told apart by what they
 * name: most come in many lines. Those to an upload name nothing that is
 * its own, but are one line each: they are told apart by their label.
 */

import type { IrcClient } from '../irc/client';
import type { Message } from '../irc/message';
import type { Bundle, Directory, Letter, Listed } from './engine';
import { fromBase64Url, toBase64Url } from '../filecrypt';
import { DATA_TAG, UPLOAD_TAG } from './wire';

/** Characters of an upload in one line. */
const PIECE = 4000;
/** Bytes of names in one line. */
const NAMES = 380;
const TIMEOUT_MS = 30_000;
/** How long an answer that did not come in time is still awaited. */
const LATE_MS = 120_000;
/** Over the server's limit of key requests: it counts the last minute. */
const LIMITED_WAIT_MS = 5000;
const LIMITED_TRIES = 14;

/** The server said no. */
export class KeysRefused extends Error {
  constructor(
    readonly code: string,
    message: string,
  ) {
    super(message);
  }
}

/** Why, in the server's words. */
const refused = (msg: Message): KeysRefused => new KeysRefused(msg.params[1] ?? '', msg.params.at(-1) ?? '');

/** One question to the server. `take` gets each line that may answer it and
 * returns whether that is all. */
interface Question {
  take: (msg: Message) => boolean;
  fail: (err: Error) => void;
}

export class ServerDirectory implements Directory {
  private readonly questions = new Set<Question>();
  /** Device lists, kept as long as the server reports changes. */
  private readonly lists = new Map<string, Promise<Listed[]>>();
  /** Uploads go one after the other: the server collects one at a time. */
  private uploads: Promise<unknown> = Promise.resolve();
  /** What was wrong with a piece of the upload under way. */
  private trouble: KeysRefused | null = null;
  private readonly off: (() => void)[];
  private disposed = false;

  /** `changed`: an account's devices did; `mail`: something came for one of
   * this account's devices. */
  constructor(
    private readonly client: IrcClient,
    private readonly events: { changed: (account: string) => void; mail: (device: string) => void },
    private readonly wait = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms)),
  ) {
    this.off = [client.onMessage((msg) => this.heard(msg)), client.onClose(() => this.reset())];
  }

  /** For good: what still waits is not sent, or it would go out for
   * whoever is logged in then. */
  dispose(): void {
    this.disposed = true;
    for (const off of this.off) off();
    this.reset();
  }

  /** Nothing asked before is answered any more, and no change reported. */
  private reset(): void {
    this.lists.clear();
    for (const question of [...this.questions]) question.fail(new KeysRefused('CLOSED', 'The connection closed'));
  }

  private heard(msg: Message): void {
    const refusal = msg.command === 'FAIL' && msg.params[0] === 'KEYS';
    if (msg.command !== 'KEYS' && !refusal) return;
    const [verb, name = ''] = msg.params;
    if (verb === 'CHANGED') {
      this.lists.delete(this.client.fold(name));
      this.events.changed(this.client.fold(name));
    } else if (verb === 'WAITING') this.events.mail(name);
    else if (refusal && !msg.tags.label && (msg.params[2] === 'DATA' || msg.params[2] === 'TO')) this.trouble ??= refused(msg);
    else for (const question of [...this.questions]) if (question.take(msg)) break;
  }

  /** `send` calls `sent` when the question goes out. */
  private ask<T>(send: (hooks: { sent: () => void }) => boolean, read: (msg: Message, done: (value: T) => void) => boolean, isMine: (context: readonly string[]) => boolean): Promise<T> {
    return new Promise<T>((resolve, reject) => {
      const end = () => {
        clearTimeout(timer);
        this.questions.delete(question);
      };
      const question: Question = {
        take: (msg) => {
          if (msg.command === 'FAIL') {
            if (!isMine(msg.params.slice(2, -1))) return false;
            question.fail(refused(msg));
            return true;
          }
          const mine = read(msg, (value) => {
            end();
            resolve(value);
          });
          // More of it may take as long again.
          if (mine && this.questions.has(question)) expect();
          return mine;
        },
        fail: (err) => {
          end();
          reject(err);
        },
      };
      // Answers come in the order of the questions. One that is late is
      // still awaited for a while, or the next question would take it for its
      // own.
      let timer: ReturnType<typeof setTimeout> | undefined;
      const expect = () => {
        clearTimeout(timer);
        timer = setTimeout(() => {
          reject(new KeysRefused('TIMEOUT', 'The server did not answer'));
          timer = setTimeout(end, LATE_MS);
        }, TIMEOUT_MS);
      };
      this.questions.add(question);
      if (!send({ sent: expect })) question.fail(new KeysRefused('CLOSED', 'Not connected'));
    });
  }

  /** Again after a while when the server says it is too much. */
  private async patiently<T>(task: () => Promise<T>): Promise<T> {
    for (let tries = 1; ; tries++) {
      if (this.disposed) throw new KeysRefused('CLOSED', 'Not in use any more');
      try {
        return await task();
      } catch (err) {
        if (!(err instanceof KeysRefused) || err.code !== 'RATE_LIMITED' || tries >= LIMITED_TRIES) throw err;
        await this.wait(LIMITED_WAIT_MS);
      }
    }
  }

  private keys(params: string[], hooks: { sent?: () => void } = {}): boolean {
    return this.client.send('KEYS', params, {}, hooks);
  }

  async devices(accounts: readonly string[]): Promise<Map<string, Listed[]>> {
    const missing = accounts.filter((a) => !this.lists.has(a));
    const answers = new Map<string, (list: Listed[] | Error) => void>();
    for (const account of missing) {
      const list = new Promise<Listed[]>((resolve, reject) => answers.set(account, (v) => (v instanceof Error ? reject(v) : resolve(v))));
      list.catch(() => this.lists.get(account) === list && this.lists.delete(account));
      this.lists.set(account, list);
    }
    // (Fourteen names fit the parameters of a line.)
    for (const some of inLines(missing, 14)) {
      const found = new Map(some.map((a) => [a, [] as Listed[]]));
      let left = some.length;
      this.ask<void>(
        (hooks) => this.keys(['DEVICES', ...some], hooks),
        (msg, done) => {
          const [verb, account = '', device = '', key = ''] = msg.params;
          const list = found.get(account);
          if (!list || (verb !== 'DEVICE' && verb !== 'ENDDEVICES')) return false;
          if (verb === 'DEVICE') list.push({ device, key });
          else {
            answers.get(account)?.(list);
            if (--left === 0) done();
          }
          return true;
        },
        () => false,
      ).catch((err: Error) => {
        for (const account of some) answers.get(account)?.(err);
      });
    }
    return new Map(await Promise.all(accounts.map(async (a) => [a, (await this.lists.get(a)) ?? []] as [string, Listed[]])));
  }

  async fetch(account: string, device: string): Promise<Bundle | null> {
    let data = '';
    try {
      return await this.patiently(() => {
        data = '';
        return this.ask<Bundle>(
          (hooks) => this.keys(['FETCH', account, device], hooks),
          (msg, done) => {
            const [verb, a, d, last = ''] = msg.params;
            if (verb !== 'BUNDLE' || a !== account || d !== device) return false;
            const piece = msg.tags[DATA_TAG];
            if (piece === undefined) done(JSON.parse(last) as Bundle);
            else {
              data += piece;
              if (isLast(last)) done(JSON.parse(new TextDecoder().decode(fromBase64Url(data))) as Bundle);
            }
            return true;
          },
          ([sub, a, d]) => sub === 'FETCH' && a === account && d === device,
        );
      });
    } catch (err) {
      if (err instanceof KeysRefused && err.code === 'NO_SUCH_DEVICE') return null;
      throw err;
    }
  }

  /** Upload `data` when no other upload is under way, `then` say what it
   * is for: the answer to the last of these lines is the one that counts. */
  private upload(data: string, answer: string, ...then: string[][]): Promise<void> {
    const run = this.uploads.then(() => this.patiently(() => this.uploadNow(data, answer, then)));
    this.uploads = run.catch(() => undefined);
    return run;
  }

  private async uploadNow(data: string, answer: string, then: string[][]): Promise<void> {
    this.trouble = null;
    // (The first one forgets what an upload that failed left behind.)
    this.keys(['DATA']);
    for (let at = 0; at < data.length; at += PIECE) this.client.send('KEYS', ['DATA'], { [UPLOAD_TAG]: data.slice(at, at + PIECE) });
    for (const line of then.slice(0, -1)) this.keys(line);
    let question: Question | undefined;
    const closed = new Promise<never>((_, reject) => this.questions.add((question = { take: () => false, fail: reject })));
    try {
      const answers = await Promise.race([closed, this.client.request('KEYS', then.at(-1), {}, { quiet: true, timeoutMs: TIMEOUT_MS })]);
      const msg = answers.find((m) => m.command === 'FAIL' || (m.command === 'KEYS' && m.params[0] === answer));
      if (!msg) throw new KeysRefused('TIMEOUT', 'The server did not answer');
      if (this.trouble) throw this.trouble;
      if (msg.command === 'FAIL') throw refused(msg);
    } finally {
      if (question) this.questions.delete(question);
    }
  }

  private put(sub: 'PUBLISH' | 'PREKEYS', device: string, value: string): Promise<void> {
    return this.upload(toBase64Url(new TextEncoder().encode(value)), 'PUBLISHED', [sub, device, '@']);
  }

  async publish(device: string, bundle: Bundle): Promise<void> {
    await this.put('PUBLISH', device, JSON.stringify(bundle));
  }

  async addPrekeys(device: string, keys: readonly string[]): Promise<void> {
    await this.put('PREKEYS', device, keys.join(' '));
  }

  async remove(device: string): Promise<void> {
    await this.ask<void>(
      (hooks) => this.keys(['REMOVE', device], hooks),
      (msg, done) => {
        if (msg.params[0] !== 'REMOVED' || msg.params[1] !== device) return false;
        done();
        return true;
      },
      ([sub, d = device]) => sub === 'REMOVE' && d === device,
    ).catch((err: unknown) => {
      if (!(err instanceof KeysRefused) || err.code !== 'NO_SUCH_DEVICE') throw err;
    });
  }

  async send(to: readonly string[], letter: string): Promise<void> {
    await this.upload(letter, 'SENT', ...inLines(to, Infinity).map((some) => ['TO', some.join(' ')]), ['SEND']);
  }

  async mail(device: string): Promise<{ letters: Letter[]; more: boolean; prekeys: number }> {
    const letters: Letter[] = [];
    let current: Letter | null = null;
    return this.ask(
      (hooks) => this.keys(['MAIL', device], hooks),
      (msg, done) => {
        const [verb, d, id = '', sender = '', part = ''] = msg.params;
        if (d !== device || (verb !== 'LETTER' && verb !== 'ENDMAIL')) return false;
        if (verb === 'ENDMAIL') {
          done({ letters, more: id === '+', prekeys: Number(sender) || 0 });
          return true;
        }
        if (current?.id !== id) current = { id, sender: this.client.fold(sender), data: '' };
        current.data += msg.tags[DATA_TAG] ?? '';
        if (isLast(part)) letters.push(current);
        return true;
      },
      ([sub, d = device]) => sub === 'MAIL' && d === device,
    );
  }

  acknowledge(device: string, ids: readonly string[]): Promise<void> {
    for (const some of inLines(ids, 12)) this.keys(['ACK', device, ...some]);
    return Promise.resolve();
  }
}

/** Whether `n/m` is the last piece. */
function isLast(part: string): boolean {
  const [n, m] = part.split('/');
  return n === m;
}

/** `names` in groups that fit a line, of at most `count`. */
function inLines(names: readonly string[], count: number): string[][] {
  const lines: string[][] = [];
  let size = Infinity;
  for (const name of names) {
    size += name.length + 1;
    if (size > NAMES || (lines.at(-1)?.length ?? 0) >= count) {
      lines.push([]);
      size = name.length + 1;
    }
    lines.at(-1)!.push(name);
  }
  return lines;
}
