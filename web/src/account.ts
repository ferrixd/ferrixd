/**
 * Managing one's own account (`ACCOUNT`): password, e-mail address, login
 * tokens, deletion; and the way back in for whoever forgot the password.
 * Passwords only ever go into these requests, whose answers are for the
 * caller alone: they appear in no conversation.
 */

import { t } from './i18n';
import { type IrcClient, WHOIS_SESSION } from './irc/client';
import { type Message, parse, serialize } from './irc/message';

type Client = Pick<IrcClient, 'request' | 'has' | 'state'>;

/** The code of the server's `NOTE`, or why it refused, in plain words. */
export type Outcome = { done: string; refused?: undefined } | { done?: undefined; refused: string };

/** `FAIL` codes with a text of ours. */
const KNOWN = new Set(['INVALID_PASSWORD', 'WEAK_PASSWORD', 'INVALID_EMAIL', 'INVALID_CODE', 'ACCOUNT_READONLY', 'RESET_UNAVAILABLE']);

function outcomeOf(command: string, answer: readonly Message[]): Outcome {
  const fail = answer.find((m) => m.command === 'FAIL' && m.params[0] === command);
  if (fail) {
    const code = fail.params[1] ?? '';
    // (How long a password must be is only in the server's words.)
    const known = KNOWN.has(code) && code !== 'WEAK_PASSWORD';
    return { refused: known ? t(`account.${code}`) : (fail.params.at(-1) ?? code) };
  }
  // `REGISTER` and `VERIFY` answer with themselves.
  const own = answer.find((m) => m.command === command && command !== 'ACCOUNT');
  if (own) return { done: command === 'VERIFY' ? 'VERIFIED' : (own.params[0] ?? '') };
  const note = answer.find((m) => m.command === 'NOTE' && m.params[0] === command);
  if (note) return { done: note.params[1] ?? '' };
  return { refused: t('account.noAnswer') };
}

async function ask(client: Client, command: string, params: readonly string[]): Promise<Outcome> {
  if (client.state.peek() !== 'connected') return { refused: t('upgrade.offline') };
  try {
    return outcomeOf(command, await client.request(command, params, {}, { quiet: true }));
  } catch {
    // The old password stands in the middle of the line.
    return { refused: t('account.unsendable') };
  }
}

export const changePassword = (client: Client, old: string, next: string): Promise<Outcome> => ask(client, 'ACCOUNT', ['PASSWORD', old, next]);
/** Set the e-mail address ('' removes it). Done with
 * `VERIFICATION_REQUIRED` it counts once its code is entered. */
export const changeEmail = (client: Client, address: string): Promise<Outcome> => ask(client, 'ACCOUNT', ['EMAIL', address || '*']);
export const verifyEmail = (client: Client, account: string, code: string): Promise<Outcome> => ask(client, 'VERIFY', [account, code]);
export const deleteAccount = (client: Client, password: string): Promise<Outcome> => ask(client, 'ACCOUNT', ['DROP', password]);

/** End every "stay logged in" and every upload token of the account, on
 * every device. */
export async function endLogins(client: Client): Promise<Outcome> {
  const logins = await ask(client, 'ACCOUNT', ['LOGINTOKEN', 'REVOKE', '*']);
  const uploads = await ask(client, 'ACCOUNT', ['TOKEN', 'REVOKE']);
  return logins.refused ? logins : uploads;
}

/** The e-mail address as the server shows it, null without one. */
export async function currentEmail(client: Client): Promise<string | null> {
  const answer = await client.request('ACCOUNT', ['INFO'], {}, { quiet: true });
  const address = answer.find((m) => m.command === 'NOTE' && m.params[1] === 'INFO' && m.params[3] === 'email')?.params[4];
  return address && address !== '-' ? address : null;
}

/** One of my connections to this server. */
export interface Device {
  /** The one of this page. */
  here: boolean;
  /** When it connected, and when it last did something (Unix ms). */
  since: number;
  active: number;
  /** Its host name or address. */
  address: string;
  secure: boolean;
}

/** The lines of a `WHOIS` answer by connection (`obby.world/whois`); none
 * from a server that does not tell. */
export function whoisSessions(answer: readonly Message[]): Message[][] {
  const sessions = new Map<string, Message[]>();
  for (const m of answer) {
    const number = m.tags[WHOIS_SESSION];
    if (number) sessions.set(number, [...(sessions.get(number) ?? []), m]);
  }
  return [...sessions.values()];
}

/** Whether these lines are about the connection of this page. */
export const isHere = (session: readonly Message[]): boolean => session.some((m) => 'ferrix.chat/this-connection' in m.tags);

/** My connections, this one first; none if the server does not tell. */
export async function ownDevices(client: Pick<IrcClient, 'request' | 'nick'>, now = Date.now()): Promise<Device[]> {
  const answer = await client.request('WHOIS', [client.nick.peek()], {}, { quiet: true });
  const devices = whoisSessions(answer).map((session): Device => {
    const line = (numeric: string) => session.find((m) => m.command === numeric);
    const [, , idle = '0', connected = '0'] = line('317')?.params ?? [];
    // "is connecting from <user>@<host> <ip>"
    const address = /@(\S+)(?: \S+)?$/.exec(line('378')?.params.at(-1) ?? '')?.[1] ?? '';
    return { here: isHere(session), since: Number(connected) * 1000, active: now - Number(idle) * 1000, address, secure: Boolean(line('671')) };
  });
  return devices.sort((a, b) => Number(b.here) - Number(a.here) || b.active - a.active);
}

/** The least length of a password, as this server announces it. */
export function minPasswordLength(client: Pick<IrcClient, 'available'>): number {
  const token = (client.available.get('draft/account-registration') ?? '').split(',').find((x) => x.startsWith('min-password-length='));
  return Number(token?.split('=')[1]) || 1;
}

/** Whether the server says that it could not send a verification code (a new
 * account does not exist any more then). */
export const isUndelivered = (msg: Message): boolean => msg.command === 'FAIL' && msg.params[0] === 'VERIFY' && msg.params[1] === 'DELIVERY_FAILED';

/** What to do if the code of a registration could not be sent, which turns
 * out only after the answer. Watched until `until` is aborted. */
export interface Undelivered {
  tell: () => void;
  until: AbortSignal;
}

/** One request on a connection of its own, which does not get as far as
 * logging in. */
function askBefore(url: string, command: string, params: readonly string[], timeoutMs = 20_000, undelivered?: Undelivered): Promise<Outcome> {
  return new Promise((resolve) => {
    let line: string;
    try {
      line = serialize(command, params);
    } catch {
      resolve({ refused: t('account.unsendable') });
      return;
    }
    let ws: WebSocket;
    let watching = false;
    let over = false;
    const finish = (outcome: Outcome) => {
      if (over) return;
      clearTimeout(timer);
      resolve(outcome);
      if (undelivered && !undelivered.until.aborted && !watching && outcome.done === 'VERIFICATION_REQUIRED') {
        watching = true;
        undelivered.until.addEventListener('abort', () => finish(outcome), { once: true });
        return;
      }
      over = true;
      try {
        ws?.close();
      } catch {
        // Already gone.
      }
    };
    const timer = setTimeout(() => finish({ refused: t('account.noAnswer') }), timeoutMs);
    try {
      ws = new WebSocket(url, ['text.ircv3.net']);
    } catch (err) {
      finish({ refused: String(err) });
      return;
    }
    ws.onopen = () => {
      // (Its answers are standard replies, for clients that know them.)
      for (const out of ['CAP LS 302', 'CAP REQ :standard-replies', line]) ws.send(out);
    };
    ws.onmessage = (event: MessageEvent) => {
      for (const text of String(event.data).split(/\r?\n/)) {
        if (over) return;
        const msg = parse(text);
        if (msg?.command === 'PING') ws.send(serialize('PONG', msg.params));
        if (watching) {
          if (!msg || !isUndelivered(msg)) continue;
          finish({ done: '' });
          undelivered?.tell();
          return;
        }
        if (msg && (msg.command === command || ((msg.command === 'NOTE' || msg.command === 'FAIL') && msg.params[0] === command))) finish(outcomeOf(command, [msg]));
      }
    };
    ws.onclose = () => finish({ refused: t('account.noAnswer') });
  });
}

/** `ACCOUNT RESET`: whoever forgot the password cannot log in. Without
 * `code` and `next` a code is sent by e-mail. */
export const resetPassword = (url: string, account: string, code?: string, next?: string, timeoutMs?: number): Promise<Outcome> => askBefore(url, 'ACCOUNT', code && next ? ['RESET', account, code, next] : ['RESET', account], timeoutMs);

/** Register where nobody can connect without an account. Done with
 * `VERIFICATION_REQUIRED` it can be used once its code is entered. */
export const registerBefore = (url: string, account: string, email: string, password: string, undelivered?: Undelivered): Promise<Outcome> => askBefore(url, 'REGISTER', [account, email || '*', password], undefined, undelivered);
export const verifyBefore = (url: string, account: string, code: string): Promise<Outcome> => askBefore(url, 'VERIFY', [account, code]);
