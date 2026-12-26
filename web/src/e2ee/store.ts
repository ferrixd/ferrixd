/**
 * Where a device keeps its keys and what it decrypted: IndexedDB, each value
 * encrypted with a key the browser does not hand out (`extractable: false`).
 * That keeps the secrets out of a copied profile's plain files; it does not
 * stop a script that runs on this page.
 */

import { dropDatabase } from './drop';

/** The store failed, not what was to be done with it: the same may succeed
 * later. */
export class StoreError extends Error {}

/** Values: bytes, or anything JSON can hold. `undefined` deletes. */
export type Change = [key: string, value: unknown];

export interface Store {
  get<T>(key: string): Promise<T | undefined>;
  list<T>(prefix: string): Promise<[string, T][]>;
  /** All of `changes` or none. */
  write(changes: readonly Change[]): Promise<void>;
  /** Delete everything. */
  destroy(): Promise<void>;
}

const utf8 = new TextEncoder();

function pack(value: unknown): Uint8Array<ArrayBuffer> {
  const body = value instanceof Uint8Array ? value : utf8.encode(JSON.stringify(value));
  const out = new Uint8Array(1 + body.length);
  out[0] = value instanceof Uint8Array ? 0 : 1;
  out.set(body, 1);
  return out;
}

function unpack(bytes: Uint8Array): unknown {
  return bytes[0] === 0 ? bytes.slice(1) : JSON.parse(new TextDecoder().decode(bytes.subarray(1)));
}

/** In memory only (tests). `dump` and `load` stand for a stolen copy. */
export class MemoryStore implements Store {
  private data = new Map<string, Uint8Array>();

  get<T>(key: string): Promise<T | undefined> {
    const bytes = this.data.get(key);
    return Promise.resolve(bytes && (unpack(bytes) as T));
  }

  list<T>(prefix: string): Promise<[string, T][]> {
    return Promise.resolve([...this.data].filter(([key]) => key.startsWith(prefix)).map(([key, bytes]) => [key, unpack(bytes) as T]));
  }

  write(changes: readonly Change[]): Promise<void> {
    for (const [key, value] of changes) {
      if (value === undefined) this.data.delete(key);
      else this.data.set(key, pack(value));
    }
    return Promise.resolve();
  }

  destroy(): Promise<void> {
    this.data.clear();
    return Promise.resolve();
  }

  copy(): MemoryStore {
    const other = new MemoryStore();
    other.data = new Map(this.data);
    return other;
  }
}

const failure = (cause: DOMException | null): StoreError => new StoreError(cause?.message || 'IndexedDB failed', { cause });

const done = <T>(request: IDBRequest<T>): Promise<T> =>
  new Promise((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(failure(request.error));
  });

const finished = (tx: IDBTransaction): Promise<void> =>
  new Promise((resolve, reject) => {
    tx.oncomplete = () => resolve();
    tx.onabort = tx.onerror = () => reject(failure(tx.error));
  });

/** How long to wait for another tab to let go of an emptied database. */
const DROP_MS = 2000;

interface Sealed {
  iv: Uint8Array<ArrayBuffer>;
  data: ArrayBuffer;
}

export class BrowserStore implements Store {
  private constructor(
    private readonly name: string,
    private readonly db: IDBDatabase,
    private readonly key: CryptoKey,
  ) {}

  /** `closed`: another tab logged out, and this store is of no use any more. */
  static async open(name: string, closed: () => void = () => undefined): Promise<BrowserStore> {
    const request = indexedDB.open(name, 1);
    request.onupgradeneeded = () => {
      request.result.createObjectStore('meta');
      request.result.createObjectStore('data');
    };
    const db = await done(request);
    // Another tab logs out: let go, so the database can be deleted.
    db.onversionchange = () => {
      db.close();
      closed();
    };
    const fresh = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);
    // (The one that is there stays: two tabs may do this at once.)
    const tx = db.transaction('meta', 'readwrite', { durability: 'strict' });
    const meta = tx.objectStore('meta');
    const known = (await done(meta.get('key'))) as CryptoKey | undefined;
    if (!known) meta.put(fresh, 'key');
    await finished(tx);
    return new BrowserStore(name, db, known ?? fresh);
  }

  private async seal(key: string, value: unknown): Promise<Sealed> {
    const iv = crypto.getRandomValues(new Uint8Array(12));
    return { iv, data: await crypto.subtle.encrypt({ name: 'AES-GCM', iv, additionalData: utf8.encode(key) }, this.key, pack(value)) };
  }

  private async open(key: string, { iv, data }: Sealed): Promise<unknown> {
    return unpack(new Uint8Array(await crypto.subtle.decrypt({ name: 'AES-GCM', iv, additionalData: utf8.encode(key) }, this.key, data)));
  }

  private begin(stores: string | string[], mode: IDBTransactionMode = 'readonly'): IDBTransaction {
    try {
      return this.db.transaction(stores, mode, { durability: 'strict' });
    } catch (err) {
      throw failure(err as DOMException); // It is closed.
    }
  }

  async get<T>(key: string): Promise<T | undefined> {
    const sealed = (await done(this.begin('data').objectStore('data').get(key))) as Sealed | undefined;
    return sealed && ((await this.open(key, sealed)) as T);
  }

  async list<T>(prefix: string): Promise<[string, T][]> {
    const data = this.begin('data').objectStore('data');
    const range = IDBKeyRange.bound(prefix, `${prefix}\uffff`);
    const [keys, values] = await Promise.all([done(data.getAllKeys(range)), done(data.getAll(range) as IDBRequest<Sealed[]>)]);
    return Promise.all(values.map(async (sealed, i) => [String(keys[i]), (await this.open(String(keys[i]), sealed)) as T] as [string, T]));
  }

  async write(changes: readonly Change[]): Promise<void> {
    // Encrypted first: a transaction ends when nothing is asked of it.
    const sealed = await Promise.all(changes.map(async ([key, value]) => [key, value === undefined ? undefined : await this.seal(key, value)] as const));
    const tx = this.begin('data', 'readwrite');
    const data = tx.objectStore('data');
    for (const [key, value] of sealed) {
      if (value) data.put(value, key);
      else data.delete(key);
    }
    await finished(tx);
  }

  async destroy(): Promise<void> {
    // Emptied first: another tab can hold up the deletion, but not this.
    let emptied = true;
    try {
      const tx = this.begin(['meta', 'data'], 'readwrite');
      tx.objectStore('meta').clear();
      tx.objectStore('data').clear();
      await finished(tx);
    } catch {
      emptied = false;
    }
    this.db.close();
    const dropped = dropDatabase(this.name);
    if (emptied) await Promise.race([dropped.catch(() => undefined), new Promise((resolve) => setTimeout(resolve, DROP_MS))]);
    else await dropped;
  }
}

const chains = new Map<string, Promise<unknown>>();

/** Run `task` alone: in this page, and among all tabs of the browser, which
 * share the store. */
export function alone<T>(name: string, task: () => Promise<T>): Promise<T> {
  const { locks } = globalThis.navigator ?? {};
  if (locks) {
    return locks.request(name, () => {
      const run = task();
      // The lock passes a failure on, but not while the page ends: Firefox
      // then reports it as one nobody handles.
      run.catch(() => undefined);
      return run;
    }) as Promise<T>;
  }
  const run = (chains.get(name) ?? Promise.resolve()).then(task, task);
  chains.set(name, run.catch(() => undefined));
  return run;
}
