/**
 * Message search on the server (`soju.im/search`): the `SEARCH` attributes
 * from what the user typed, and the results as chat lines.
 */

import { escapeTagValue } from './irc/message';
import type { IrcClient } from './irc/client';

export const SEARCH_CAP = 'soju.im/search';
/** Results asked for at once. */
export const SEARCH_LIMIT = 50;

export interface SearchQuery {
  text: string;
  /** Only in this channel or conversation. */
  in?: string;
  from?: string;
}

/** Read `from:nick` and `in:#channel` out of the typed text; the rest is
 * what to look for. */
export function parseSearch(typed: string): SearchQuery {
  const query: SearchQuery = { text: '' };
  const words: string[] = [];
  for (const word of typed.trim().split(/\s+/)) {
    const [, key, value] = /^(from|von|in):(.+)$/i.exec(word) ?? [];
    if (!key || !value) words.push(word);
    else if (key.toLowerCase() === 'in') query.in = value;
    else query.from = value.replace(/^@/, '');
  }
  query.text = words.join(' ').trim();
  return query;
}

/** The `SEARCH` parameter: attributes in message-tag syntax. */
export function searchAttributes(query: SearchQuery, limit = SEARCH_LIMIT): string {
  const attributes: [string, string | undefined][] = [
    ['in', query.in],
    ['from', query.from],
    ['text', query.text],
    ['limit', String(limit)],
  ];
  return attributes
    .filter((entry): entry is [string, string] => Boolean(entry[1]))
    .map(([key, value]) => `${key}=${escapeTagValue(value)}`)
    .join(';');
}

export function searchAvailable(client: IrcClient): boolean {
  return client.has(SEARCH_CAP) && client.has('labeled-response') && client.has('batch');
}
