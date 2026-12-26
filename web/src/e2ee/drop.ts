/** Delete the database `name`, with the keys of a device in it. Apart from
 * the store itself: a logout needs it also where that was never loaded. */
export function dropDatabase(name: string): Promise<void> {
  const { indexedDB } = globalThis;
  if (!indexedDB) return Promise.resolve();
  return new Promise((resolve, reject) => {
    const request = indexedDB.deleteDatabase(name);
    request.onsuccess = () => resolve();
    request.onerror = () => reject(request.error ?? new Error('IndexedDB failed'));
  });
}
