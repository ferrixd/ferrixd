/** Deleting the databases with a device's keys. Apart from the store itself:
 * a logout needs it also where that was never loaded. */

import { read, write } from '../remember';

/** The databases that are still to be deleted. */
const KEY = 'ferrix.e2ee.drop';

const waiting = (): string[] => {
  const names = read(KEY);
  return Array.isArray(names) ? names.filter((n): n is string => typeof n === 'string') : [];
};

/** `name` has to go, even if this page ends before it is gone: the next one
 * goes on with it (`finishDrops`). */
export function dropLater(name: string): void {
  write(KEY, [...new Set([...waiting(), name])]);
}

/** `name` is gone, or in use again. */
export function dropSettled(name: string): void {
  const left = waiting().filter((n) => n !== name);
  write(KEY, left.length ? left : undefined);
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
