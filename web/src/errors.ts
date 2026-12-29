/** What the server's error numerics mean, in the user's language. */

import { t } from './i18n';
import type { Message } from './irc/message';

/** The numerics with a text of ours, and what their parameters are. */
const KNOWN: Record<string, readonly string[]> = {
  '401': ['name'],
  '403': ['name'],
  '404': ['name'],
  '432': ['name'],
  '433': ['name'],
  '441': ['nick', 'name'],
  '442': ['name'],
  '443': ['nick', 'name'],
  '471': ['name'],
  '473': ['name'],
  '474': ['name'],
  '475': ['name'],
  '478': ['name'],
  '482': ['name'],
  '486': ['name'],
};

/** The channel modes that refuse a message (`Cannot send to channel (+c: …)`)
 * and have a text of ours that says what to do about it. */
const REFUSING: Record<string, string> = { M: 'serverErrors.e404M', c: 'serverErrors.e404c' };

/** Why a channel does not take a message, if a mode we can explain says so. */
function refusal(msg: Message): string | undefined {
  const mode = msg.command === '404' ? /\(\+([A-Za-z]): /.exec(msg.params.at(-1) ?? '')?.[1] : undefined;
  const text = mode && REFUSING[mode];
  return text && t(text, { name: msg.params[1] ?? '' });
}

/** Why a message of ours was refused, for the place where it stands. */
export function whyRefused(msg: Message): string {
  return refusal(msg) ?? (msg.command === '486' ? plainError(msg) : (msg.params.at(-1) ?? ''));
}

/** An error numeric in plain words, or in the server's. */
export function plainError(msg: Message): string {
  const why = refusal(msg);
  if (why) return why;
  const names = KNOWN[msg.command];
  if (!names) return msg.params.at(-1) ?? '';
  const values = Object.fromEntries(names.map((name, i) => [name, msg.params[i + 1] ?? '']));
  return t(`serverErrors.e${msg.command}`, values);
}
