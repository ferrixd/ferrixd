/**
 * What this browser remembers about the user's conversations: the channels
 * to join again, their keys, and the direct conversations that were open.
 * Channel names stay after a logout (the next login starts where it left
 * off); keys and the people one wrote to do not.
 */

const CHANNELS = 'ferrix.channels';
const KEYS = 'ferrix.channelKeys';
const QUERIES = 'ferrix.queries';

/** The value stored under `key`, or undefined (nothing there, not JSON, no
 * storage). */
export function read(key: string): unknown {
  try {
    return JSON.parse(localStorage.getItem(key) ?? 'null') ?? undefined;
  } catch {
    return undefined;
  }
}

/** Store `value`, or forget it when undefined. False if that failed. */
export function write(key: string, value: unknown): boolean {
  try {
    if (value === undefined) localStorage.removeItem(key);
    else localStorage.setItem(key, JSON.stringify(value));
    return true;
  } catch {
    // Storage full or blocked: remembered for this page only.
    return false;
  }
}

const strings = (value: unknown): string[] => (Array.isArray(value) ? value.filter((v): v is string => typeof v === 'string') : []);

/** The entries of a stored object whose values are of `type`. */
function entries<T>(value: unknown, type: 'string' | 'number'): [string, T][] {
  if (typeof value !== 'object' || value === null) return [];
  return Object.entries(value).filter((e): e is [string, T] => typeof e[1] === type);
}

export const savedChannels = (): string[] => strings(read(CHANNELS));
export const saveChannels = (names: readonly string[]): boolean => write(CHANNELS, names);

/** Channel keys by (folded) channel name. */
export const savedKeys = (): Map<string, string> => new Map(entries<string>(read(KEYS), 'string'));
export const saveKeys = (keys: ReadonlyMap<string, string>): boolean => write(KEYS, keys.size ? Object.fromEntries(keys) : undefined);

/** The direct conversations of one account (or of guests: ''). */
export interface SavedQueries {
  account: string;
  open: string[];
  /** Closed ones, and up to when (server time) they had been read. */
  closed: Map<string, number>;
  /** The newest message seen in any of them. */
  seen: number;
}

export function savedQueries(account: string): SavedQueries {
  const none = { account, open: [], closed: new Map<string, number>(), seen: 0 };
  const raw = read(QUERIES);
  if (typeof raw !== 'object' || raw === null) return none;
  const saved = raw as Record<string, unknown>;
  if (saved.account !== account) return none;
  return { account, open: strings(saved.open), closed: new Map(entries<number>(saved.closed, 'number')), seen: typeof saved.seen === 'number' ? saved.seen : 0 };
}

export const saveQueries = (queries: SavedQueries): boolean => write(QUERIES, { ...queries, closed: Object.fromEntries(queries.closed) });

/** A logout: what tells the next person at this browser about this one. */
export function forgetPeople(): void {
  write(KEYS, undefined);
  write(QUERIES, undefined);
}
