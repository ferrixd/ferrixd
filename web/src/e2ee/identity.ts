/**
 * Who a device belongs to. Every account has one long-term key (Ed25519);
 * the devices its owner approved have it and sign new ones with it. Each
 * device has a key of its own, which signs its messages. Both are named in
 * the MLS credential, so whoever reads a message can check it without the
 * server.
 */

import { ed25519 } from '@noble/curves/ed25519.js';

import { fromBase64Url, toBase64Url } from '../filecrypt';

const utf8 = new TextEncoder();
const LABEL = 'ferrix-e2ee device 1';
/** The published identity key of a device nobody approved yet. */
const PENDING = 'pending_';

export interface AccountKey {
  /** base64url. */
  pub: string;
  secret: string;
}

/** The identity in an MLS credential. */
export interface Credential {
  account: string;
  device: string;
  /** The account's public key, or this device's own while it is `pending`. */
  key: string;
  /** Signature of `key` over the account, the device and its public key. */
  cert: string;
  pending?: true;
}

export function newAccountKey(): AccountKey {
  const { secretKey, publicKey } = ed25519.keygen();
  return { pub: toBase64Url(publicKey), secret: toBase64Url(secretKey) };
}

/** The account key with this secret; throws if it is none. */
export function accountKey(secret: string): AccountKey {
  return { pub: toBase64Url(ed25519.getPublicKey(fromBase64Url(secret))), secret };
}

/** Length-prefixed, so no two inputs read the same. */
function statement(...parts: (string | Uint8Array)[]): Uint8Array {
  const bytes = parts.map((p) => (typeof p === 'string' ? utf8.encode(p) : p));
  const out = new Uint8Array(bytes.reduce((n, b) => n + 2 + b.length, 0));
  const view = new DataView(out.buffer);
  let at = 0;
  for (const b of bytes) {
    view.setUint16(at, b.length);
    out.set(b, at + 2);
    at += 2 + b.length;
  }
  return out;
}

/** The certificate of `account` for a device's public key. */
export function certify(key: AccountKey, account: string, device: string, devicePub: Uint8Array): string {
  return toBase64Url(ed25519.sign(statement(LABEL, account, device, devicePub), fromBase64Url(key.secret)));
}

export function encodeCredential(c: Credential): Uint8Array {
  return utf8.encode(JSON.stringify(c));
}

/** The credential in `identity`, if it is genuine for the device key
 * `devicePub`: signed by the account key it names, or by the device itself
 * while it is pending. */
export function readCredential(identity: Uint8Array, devicePub: Uint8Array): Credential | null {
  try {
    const c = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(identity)) as Credential;
    if (![c.account, c.device, c.key, c.cert].every((v) => typeof v === 'string' && v)) return null;
    if (c.pending !== undefined && c.pending !== true) return null;
    if (c.pending) return c.key === toBase64Url(devicePub) && c.cert === 'none' ? c : null;
    const signed = ed25519.verify(fromBase64Url(c.cert), statement(LABEL, c.account, c.device, devicePub), fromBase64Url(c.key), { zip215: false });
    return signed ? c : null;
  } catch {
    return null;
  }
}

/** What a device publishes as its identity key: other devices of the account
 * see from it that it waits for approval. */
export const publishedKey = (c: Credential): string => (c.pending ? PENDING + c.key : c.key);

/** An identity key from the directory. */
export function readPublishedKey(text: string): { key: string; pending: boolean } {
  return text.startsWith(PENDING) ? { key: text.slice(PENDING.length), pending: true } : { key: text, pending: false };
}

/** The number both sides see alike when both have the right keys: twelve
 * groups of five digits. */
export async function safetyNumber(a: { account: string; key: string }, b: { account: string; key: string }): Promise<string> {
  const [first, second] = a.account < b.account ? [a, b] : [b, a];
  const input = statement('ferrix-e2ee safety 1', first.account, fromBase64Url(first.key), second.account, fromBase64Url(second.key));
  const digest = new Uint8Array(await crypto.subtle.digest('SHA-512', input as Uint8Array<ArrayBuffer>));
  const groups: string[] = [];
  for (let g = 0; g < 12; g++) {
    let n = 0;
    for (let i = 0; i < 5; i++) n = n * 256 + (digest[g * 5 + i] ?? 0);
    groups.push(String(n % 100000).padStart(5, '0'));
  }
  return groups.join(' ');
}

// ----- approving a device --------------------------------------------------

/** Without the letters and digits that look alike. */
const ALPHABET = 'ABCDEFGHJKMNPQRSTVWXYZ0123456789';
const FINGERPRINT = 10;
const SECRET = 5;

function base32(bytes: Uint8Array): string {
  let bits = '';
  for (const b of bytes) bits += b.toString(2).padStart(8, '0');
  return (bits.match(/.{5}/g) ?? []).map((five) => ALPHABET[parseInt(five, 2)]).join('');
}

/** The code a new device shows: a fingerprint of its key, so the server
 * cannot put another in its place, and a secret, so it knows that who
 * approves it has seen the code. */
export async function approvalCode(devicePub: string, secret: Uint8Array): Promise<string> {
  const print = await digest('ferrix-e2ee device code 1', devicePub);
  const text = base32(new Uint8Array([...print.slice(0, FINGERPRINT), ...secret]));
  return (text.match(/.{4}/g) ?? []).join(' ');
}

export const newApprovalSecret = (): Uint8Array => crypto.getRandomValues(new Uint8Array(SECRET));

/** The code as typed: whatever case, spacing and look-alike letters. */
export function readCode(typed: string): string {
  const text = typed.toUpperCase().replace(/[^A-Z0-9]/g, '').replace(/O/g, '0').replace(/[IL]/g, '1').replace(/U/g, 'V');
  return (text.match(/.{1,4}/g) ?? []).join(' ');
}

/** Whether `code` belongs to the device key the directory shows. */
export async function codeMatches(code: string, devicePub: string): Promise<boolean> {
  const shown = await approvalCode(devicePub, new Uint8Array(SECRET));
  const length = (FINGERPRINT * 8) / 5;
  const head = (text: string) => text.replaceAll(' ', '').slice(0, length);
  return code.replaceAll(' ', '').length === ((FINGERPRINT + SECRET) * 8) / 5 && head(code) === head(shown);
}

/** Proof that the sender of an account key has seen `code`. */
export async function approvalMac(code: string, accountPub: string, devicePub: string): Promise<string> {
  const key = await crypto.subtle.importKey('raw', utf8.encode(code), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
  return toBase64Url(new Uint8Array(await crypto.subtle.sign('HMAC', key, statement('ferrix-e2ee approve 1', accountPub, devicePub) as Uint8Array<ArrayBuffer>)));
}

async function digest(...parts: string[]): Promise<Uint8Array> {
  return new Uint8Array(await crypto.subtle.digest('SHA-256', statement(...parts) as Uint8Array<ArrayBuffer>));
}
