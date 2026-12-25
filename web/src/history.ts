/**
 * Pages of `CHATHISTORY` and the lines already there: where a page starts
 * and ends, how the two are merged, and what a page says about messages
 * deleted while this client was away.
 */

import { type Message, formatTime, parseTime } from './irc/message';
import type { Line } from './state';

/** A place in the history, as the protocol can name it. */
export interface Cursor {
  time: number;
  msgid?: string;
}

/** Tag of an answer that reached the end of the history. */
export const HISTORY_END = 'draft/chathistory-end';

/** Tag of a message sent along with the one before it (a reaction to it). It
 * can be much newer than the page, so it says nothing about where the page
 * ends or how full it is. */
export const HISTORY_CONTEXT = 'draft/chathistory-context';

/** The `CHATHISTORY` selector for `cursor`. */
export function selector(cursor: Cursor): string {
  return cursor.msgid ? `msgid=${cursor.msgid}` : `timestamp=${formatTime(cursor.time)}`;
}

/** Where `message` stands in the history. */
export function cursorOf(message: Message): Cursor {
  const cursor: Cursor = { time: parseTime(message.tags.time) };
  if (message.tags.msgid) cursor.msgid = message.tags.msgid;
  return cursor;
}

export function cursorAt(line: Line): Cursor {
  return line.msgid ? { time: line.time, msgid: line.msgid } : { time: line.time };
}

/** While a reconnect's history is fetched: the newest message we had before
 * it, and the pages left to reach it. */
export interface Gap {
  until: number;
  /** Of the message at `until`, to tell it from others of that moment. */
  msgid: string | undefined;
  pages: number;
}

/** Whether a full page of history leaves some of the gap open. */
export function leavesOpen(gap: Gap, page: readonly Cursor[]): boolean {
  const oldest = page[0];
  if (!oldest || (gap.msgid && page.some((c) => c.msgid === gap.msgid))) return false;
  return gap.msgid ? oldest.time >= gap.until : oldest.time > gap.until;
}

/** `current` with a page of history in it. Sorting by time alone cannot order
 * messages of the very same millisecond: the page's own order does, around
 * the messages both have. */
export function withPage(current: readonly Line[], page: readonly Line[], known: ReadonlySet<string | undefined>, place: 'latest' | 'before'): Line[] {
  const ahead = new Map<string, Line[]>();
  let run: Line[] = [];
  let last: string | undefined;
  for (const line of page) {
    if (line.msgid && known.has(line.msgid)) {
      ahead.set(line.msgid, run);
      last = line.msgid;
      run = [];
    } else run.push(line);
  }
  const merged = place === 'before' && !last ? [...run] : [];
  for (const line of current) {
    if (line.msgid) merged.push(...(ahead.get(line.msgid) ?? []));
    merged.push(line);
    if (last && line.msgid === last) merged.push(...run);
  }
  if (place === 'latest' && !last) merged.push(...run);
  return merged;
}

/** Lines of events: a live one has no message ID, the stored one has. */
const EVENTS = new Set(['join', 'part', 'quit', 'nick', 'kick', 'topic', 'mode']);
/** How far apart the times of the two may be. */
const SAME_EVENT_MS = 3000;

/** `current` with the message IDs of `page` for events that came live, so
 * the stored copy of one is not shown next to it. */
export function adopt(current: readonly Line[], page: readonly Line[]): readonly Line[] {
  const known = new Set(current.map((l) => l.msgid).filter(Boolean));
  const stored = new Map<string, Line[]>();
  const name = (l: Line) => `${l.kind}\0${l.nick}\0${l.text}`;
  for (const line of page) {
    if (!line.msgid || known.has(line.msgid) || !EVENTS.has(line.kind)) continue;
    stored.set(name(line), [...(stored.get(name(line)) ?? []), line]);
  }
  if (!stored.size) return current;
  let changed = false;
  const lines = current.map((line) => {
    if (line.msgid || !EVENTS.has(line.kind)) return line;
    const same = stored.get(name(line));
    const at = same?.findIndex((l) => Math.abs(l.time - line.time) <= SAME_EVENT_MS) ?? -1;
    const copy = same?.[at];
    if (!same || !copy?.msgid) return line;
    same.splice(at, 1);
    changed = true;
    return { ...line, msgid: copy.msgid };
  });
  return changed ? lines : current;
}

/** The messages of `current` the server no longer has: they stand between
 * the first message of `page` and `until`, and the page does not contain
 * them. Only a page that has some of the same messages says so: a server
 * that lost its history (or keeps none) deleted nothing. */
export function deletedIn(current: readonly Line[], page: readonly Cursor[], until: number): Set<string> {
  const kept = new Set(page.map((c) => c.msgid));
  const from = page[0]?.time;
  const gone = new Set<string>();
  if (from === undefined || !current.some((l) => l.msgid && kept.has(l.msgid))) return gone;
  for (const line of current) {
    if (line.msgid && !line.redacted && !EVENTS.has(line.kind) && line.time > from && line.time <= until && !kept.has(line.msgid)) gone.add(line.msgid);
  }
  return gone;
}

/** A reaction set (`on`) or taken back. */
export interface Reaction {
  target: string;
  emoji: string;
  nick: string;
  on: boolean;
}

/** Reactions known for messages that are not loaded: seen in a newer page
 * than the message itself, or on a line dropped from a long conversation. */
export class LooseReactions {
  private readonly byMessage = new Map<string, { reactions: Record<string, string[]>; later: Reaction[] }>();
  /** The reaction messages already counted, so a page read twice does not
   * bring one back that was taken away (or name an old nick) since. */
  private readonly seen = new Set<string>();

  constructor(private readonly limit = 2000) {}

  /** Whether the reaction with this message ID is new (it is not after). */
  first(msgid: string | undefined): boolean {
    if (!msgid) return true;
    if (this.seen.has(msgid)) return false;
    this.seen.add(msgid);
    bound(this.seen, this.limit * 2);
    return true;
  }

  add(reaction: Reaction): void {
    this.entry(reaction.target).later.push(reaction);
  }

  /** Keep the reactions of a line that is no longer loaded. */
  keep(line: Line): void {
    if (line.msgid && Object.keys(line.reactions).length) this.entry(line.msgid).reactions = line.reactions;
  }

  /** What is known for `msgid`, which is loaded (again) from now on. */
  take(msgid: string): { reactions: Record<string, string[]>; later: Reaction[] } | undefined {
    const entry = this.byMessage.get(msgid);
    this.byMessage.delete(msgid);
    return entry;
  }

  private entry(msgid: string): { reactions: Record<string, string[]>; later: Reaction[] } {
    let entry = this.byMessage.get(msgid);
    if (!entry) {
      this.byMessage.set(msgid, (entry = { reactions: {}, later: [] }));
      bound(this.byMessage, this.limit);
    }
    return entry;
  }
}

/** Forget the oldest entries beyond `limit`. */
function bound(all: { size: number; keys(): Iterator<string>; delete(key: string): boolean }, limit: number): void {
  while (all.size > limit) {
    const first = all.keys().next();
    if (first.done) return;
    all.delete(first.value);
  }
}
