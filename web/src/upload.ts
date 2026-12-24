/**
 * File uploads to the server's `soju.im/FILEHOST` endpoint, with a
 * password (HTTP Basic) or an `ACCOUNT TOKEN` bearer token.
 *
 * Every upload is end-to-end encrypted first (see `filecrypt.ts`): the
 * server receives only ciphertext, and the key is only in the returned
 * link's fragment.
 */

import { ENCRYPTED_MIME, MAX_FETCH_BYTES, cryptoAvailable, encryptFile, encryptedLink, kindOf } from './filecrypt';
import { t } from './i18n';
import { toBase64 } from './irc/sasl';

export class UploadError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

/** How an upload authenticates: the account password (HTTP Basic) or a
 * bearer token from `ACCOUNT TOKEN` (passkey and certificate logins). */
export type UploadAuth = { account: string; password: string } | { token: string };

/** Where and how to upload. */
export interface UploadTarget {
  endpoint: string;
  auth: UploadAuth;
}

export function authorization(auth: UploadAuth): string {
  return 'token' in auth ? `Bearer ${auth.token}` : `Basic ${toBase64(`${auth.account}:${auth.password}`)}`;
}

/** How far an upload is, and how to stop it. */
export interface UploadWatch {
  /** Called with the part (0 to 1) that has been sent. */
  progress?: (part: number) => void;
  signal?: AbortSignal;
}

/** An upload the user stopped. */
export class UploadCancelled extends Error {}

interface Answer {
  status: number;
  text: string;
  location: string | null;
}

/** POST `body`. (Not `fetch`: that does not tell how much has been sent.) */
function post(endpoint: string, headers: Record<string, string>, body: Blob, { progress, signal }: UploadWatch): Promise<Answer> {
  return new Promise((resolve, reject) => {
    const request = new XMLHttpRequest();
    request.open('POST', endpoint);
    for (const [name, value] of Object.entries(headers)) request.setRequestHeader(name, value);
    let sent = false;
    progress?.(0);
    request.upload.onprogress = (e) => {
      if (e.lengthComputable) progress?.(e.loaded / e.total);
    };
    request.upload.onload = () => {
      sent = true;
      progress?.(1);
    };
    request.onload = () => resolve({ status: request.status, text: request.responseText.trim(), location: request.getResponseHeader('Location') });
    request.onerror = () => reject(new UploadError(0, t('media.uploadFailed')));
    request.onabort = () => reject(new UploadCancelled());
    // Once all of it is there the server keeps the file, whether or not
    // somebody waits for its answer: `upload` then deletes it.
    signal?.addEventListener('abort', () => {
      if (!sent) request.abort();
    });
    request.send(body);
  });
}

/** Encrypt and upload `file` (named `name`); returns the link to share,
 * which carries the decryption key in its fragment. A cancelled upload
 * leaves nothing on the server. */
export async function upload(endpoint: string, auth: UploadAuth, file: Blob, name: string, watch: UploadWatch = {}): Promise<string> {
  if (!cryptoAvailable()) {
    // Never fall back to a plain upload: no encryption, no upload.
    throw new UploadError(0, t('media.noCrypto'));
  }
  // Clients open encrypted links only up to MAX_FETCH_BYTES: a larger
  // upload would make a link nobody can open.
  const tooLarge = () => new UploadError(413, t('media.tooLarge', { max: `${Math.floor(MAX_FETCH_BYTES / 1024 / 1024)} MiB` }));
  if (file.size > MAX_FETCH_BYTES) throw tooLarge();
  const type = file.type || 'application/octet-stream';
  const { body, key } = await encryptFile(file, name, type);
  if (body.size > MAX_FETCH_BYTES) throw tooLarge();
  const stopped = () => watch.signal?.aborted ?? false;
  if (stopped()) throw new UploadCancelled();
  const answer = await post(endpoint, { Authorization: authorization(auth), 'Content-Type': ENCRYPTED_MIME }, body, watch);
  if (answer.status !== 201) throw new UploadError(answer.status, answer.text || `${t('media.uploadFailed')} (${answer.status})`);
  const url = new URL(answer.location ?? answer.text, endpoint).toString();
  if (stopped()) {
    await fetch(url, { method: 'DELETE', headers: { Authorization: authorization(auth) }, credentials: 'omit' }).catch(() => undefined);
    throw new UploadCancelled();
  }
  return encryptedLink(url, kindOf(type), key);
}
