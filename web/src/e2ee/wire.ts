/**
 * What encrypted messages look like on the wire
 * (`docs/internals/message-encryption.md` specifies all of it).
 */

import { fromBase64Url, toBase64Url } from '../filecrypt';

/** The tag that carries a message's ciphertext: `1:<base64url>`. */
export const MESSAGE_TAG = '+ferrix.chat/e2ee';
/** A piece of a long upload to the server, and of a long answer. */
export const UPLOAD_TAG = '+ferrix.chat/data';
export const DATA_TAG = 'ferrix.chat/data';
/** What the server shows in place of the text to clients without support. */
export const FALLBACK_TEXT = '[Encrypted message: this client cannot show it]';
/** Most characters of a tag value the server takes. */
const MAX_VALUE = 4000;
/** Bytes of text in one message: with everything around it, MLS's
 * framing included, it stays below `MAX_VALUE`. */
export const MAX_TEXT = 2300;
/** Plaintexts are filled up to a multiple of this many bytes. */
const PAD = 160;

const utf8 = new TextEncoder();

/** Which conversation a message belongs to: a channel, or the two accounts
 * of a direct one (folded, sorted). */
export type Place = string | readonly [string, string];

export const dmPlace = (a: string, b: string): Place => (a < b ? [a, b] : [b, a]);
export const samePlace = (a: unknown, b: Place): boolean => JSON.stringify(a) === JSON.stringify(b);
/** A place as a database key. */
export const placeKey = (place: Place): string => (typeof place === 'string' ? place : `@${place.join(',')}`);

/** The plaintext of a message or reaction. */
export interface Content {
  /** Where it was said: a server cannot move it elsewhere. */
  to: Place;
  text?: string;
  /** A `/me`. */
  action?: true;
  /** The message it answers, or the one a reaction belongs to. */
  reply?: string;
  /** A voice message's duration and waveform (as in `+ferrix.chat/voice`). */
  voice?: string;
  react?: string;
  unreact?: string;
}

/** A message between devices, never shown: only its sender's group is new,
 * or it carries one of these. */
export type Note =
  | { note: 'approve'; key: string; mac: string; sync: Shared }
  | { note: 'sync'; sync: Shared }
  /** The sender cannot read this group: its owner is to start a new one. */
  | { note: 'renew'; group: string };

/** What an account's devices tell each other. */
export interface Shared {
  /** Account to its key, and whether the user compared it. */
  pins: Record<string, { key: string; verified: boolean; at: number }>;
  /** Device to the name the user gave it. */
  names: Record<string, string>;
  /** Encrypted conversations (`placeKey`). */
  places: Record<string, boolean>;
}

const isText = (v: unknown): v is string | undefined => v === undefined || typeof v === 'string';

export function encodeContent(content: Content): Uint8Array {
  const json = utf8.encode(JSON.stringify(content));
  // JSON ignores spaces at the end: they hide the exact length.
  const out = new Uint8Array(Math.ceil((json.length + 1) / PAD) * PAD).fill(0x20);
  out.set(json);
  return out;
}

export const encodeNote = (note: Note): Uint8Array => utf8.encode(JSON.stringify(note));

export function decodeContent(bytes: Uint8Array): Content | null {
  const v = parse(bytes) as Partial<Content> | null;
  if (!v || !v.to || ![v.text, v.reply, v.voice, v.react, v.unreact].every(isText)) return null;
  if (v.text === undefined && !v.react && !v.unreact) return null;
  return v as Content;
}

export function decodeNote(bytes: Uint8Array): Note | null {
  const v = parse(bytes) as Partial<Note> | null;
  return v && typeof v.note === 'string' ? (v as Note) : null;
}

function parse(bytes: Uint8Array): unknown {
  try {
    const v: unknown = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes));
    return typeof v === 'object' && !Array.isArray(v) ? v : null;
  } catch {
    return null;
  }
}

/** The tag value for an MLS message. */
export function tagValue(message: Uint8Array): string {
  const value = `1:${toBase64Url(message)}`;
  if (value.length > MAX_VALUE) throw new Error('The encrypted message is too long');
  return value;
}

/** The MLS message in a tag value; null for another version or garbage. */
export function fromTagValue(value: string): Uint8Array | null {
  if (!/^1:[A-Za-z0-9_-]+$/.test(value)) return null;
  try {
    return fromBase64Url(value.slice(2));
  } catch {
    return null;
  }
}

/** What goes to the mailbox: a Welcome, and maybe a first message in the
 * group it opens. `01 ‖ u32 length of the Welcome ‖ Welcome ‖ message`. */
export function encodeLetter(welcome: Uint8Array, message?: Uint8Array): string {
  const out = new Uint8Array(5 + welcome.length + (message?.length ?? 0));
  out[0] = 1;
  new DataView(out.buffer).setUint32(1, welcome.length);
  out.set(welcome, 5);
  if (message) out.set(message, 5 + welcome.length);
  return toBase64Url(out);
}

export function decodeLetter(text: string): { welcome: Uint8Array; message?: Uint8Array } | null {
  let bytes: Uint8Array;
  try {
    bytes = fromBase64Url(text);
  } catch {
    return null;
  }
  if (bytes[0] !== 1 || bytes.length < 6) return null;
  const end = 5 + new DataView(bytes.buffer, bytes.byteOffset).getUint32(1);
  if (end > bytes.length) return null;
  const message = bytes.slice(end);
  return { welcome: bytes.slice(5, end), ...(message.length ? { message } : {}) };
}

/** Cut a text into pieces of at most `MAX_TEXT` bytes, at line breaks or
 * spaces where there are any; joined, they are the text again. */
export function cutText(text: string, max = MAX_TEXT): string[] {
  const pieces: string[] = [];
  let rest = text;
  while (costOf(rest) > max) {
    let end = 0;
    let cost = 0;
    for (const char of rest) {
      cost += costOf(char);
      if (cost > max) break;
      end += char.length;
    }
    const head = rest.slice(0, end);
    const at = Math.max(head.lastIndexOf('\n'), head.lastIndexOf(' ')) + 1;
    // (Not after the first few words only.)
    const cut = at > end / 2 ? at : end;
    pieces.push(rest.slice(0, cut));
    rest = rest.slice(cut);
  }
  if (rest || !pieces.length) pieces.push(rest);
  return pieces;
}

/** Bytes of `text` as JSON has it. */
const costOf = (text: string): number => utf8.encode(JSON.stringify(text)).length - 2;
