/**
 * Text typed but not sent, kept across a reload of this tab (session
 * storage: it goes with the tab, and with a logout). The composer keeps
 * the live copy; this is the one that survives the page.
 */

const KEY = 'ferrix.drafts';

function read(): Record<string, string> {
  try {
    const raw: unknown = JSON.parse(sessionStorage.getItem(KEY) ?? '{}');
    if (typeof raw !== 'object' || raw === null) return {};
    return Object.fromEntries(Object.entries(raw).filter((e): e is [string, string] => typeof e[1] === 'string'));
  } catch {
    return {};
  }
}

export function savedDraft(buffer: string): string {
  const all = read();
  return Object.hasOwn(all, buffer) ? (all[buffer] ?? '') : '';
}

/** Remember `text` for `buffer` (or forget it, when empty). */
export function saveDraft(buffer: string, text: string): void {
  const entries = Object.entries(read()).filter(([key]) => key !== buffer);
  if (text) entries.push([buffer, text]);
  try {
    if (entries.length) sessionStorage.setItem(KEY, JSON.stringify(Object.fromEntries(entries)));
    else sessionStorage.removeItem(KEY);
  } catch {
    // Storage full or blocked: the draft lives as long as the page.
  }
}

export function clearDrafts(): void {
  try {
    sessionStorage.removeItem(KEY);
  } catch {
    // Nothing was stored, then.
  }
}
