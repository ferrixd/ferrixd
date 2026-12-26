/** Deleting the databases with a device's keys. Apart from the store itself:
 * a logout needs it also where that was never loaded. */

import { write } from '../remember';

/** A database that is still to be deleted: a record of its own, so that tabs
 * which finish at the same time do not undo each other's. */
const NOTED = 'ferrix.e2ee.drop ';

const waiting = (): string[] => {
  try {
    const keys = Array.from({ length: localStorage.length }, (_, i) => localStorage.key(i) ?? '');
    return keys.filter((key) => key.startsWith(NOTED)).map((key) => key.slice(NOTED.length));
  } catch {
    // The storage is blocked: nothing was noted.
    return [];
  }
};

/** `name` has to go, even if this page ends before it is gone: the next one
 * goes on with it (`finishDrops`). */
export function dropLater(name: string): void {
  write(NOTED + name, true);
}

/** `name` is gone, or in use again. */
export function dropSettled(name: string): void {
  write(NOTED + name, undefined);
}

/** Delete the database `name`, with the keys of a device in it. */
export async function dropDatabase(name: string): Promise<void> {
  const { indexedDB } = globalThis;
  dropLater(name);
  if (indexedDB) {
    await new Promise<void>((resolve, reject) => {
      const request = indexedDB.deleteDatabase(name);
      request.onsuccess = () => resolve();
      request.onerror = () => reject(request.error ?? new Error('IndexedDB failed'));
    });
  }
  dropSettled(name);
}

/** Delete what a logout could not. */
export async function finishDrops(): Promise<void> {
  await Promise.all(waiting().map((name) => dropDatabase(name).catch((err: unknown) => console.warn('The encryption keys were not deleted', err))));
}
