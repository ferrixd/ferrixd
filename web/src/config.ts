/**
 * What the client learns about its server from `/config.json` (served by
 * ferrixd's `[web]` listener). Missing when the client is hosted elsewhere;
 * the user then enters the WebSocket address.
 */

export interface ServerConfig {
  network?: string;
  server?: string;
  version?: string;
  /** Absolute `wss://…/irc` URL derived from `websocket_path`. */
  websocketUrl?: string;
  filehost?: string;
  /** Accounts can be registered (here: also before connecting, if that
   * takes an account). */
  registration: boolean;
  /** The servers (WebSocket addresses) to which nobody can connect without
   * an account: this one, and those that said so. */
  accountRequired: Set<string>;
  calls: boolean;
  e2ee: boolean;
  /** Passkey login (SASL `WEBAUTHN`); undefined when unknown. */
  passkeys?: boolean;
  /** The least length of a new password (1: any). */
  minPasswordLength: number;
  /** A forgotten password can be reset by e-mail. */
  passwordReset: boolean;
  /** New accounts have to enter a code sent by e-mail, or some still have to;
   * undefined when unknown. */
  emailVerification?: boolean;
}

/** Take what the server at `url` says about it now (`ISUPPORT`), which can
 * change while connected. */
export function noteAccountRequired(config: ServerConfig, url: string, isupport: ReadonlyMap<string, string>): void {
  if (isupport.has('draft/ACCOUNTREQUIRED')) config.accountRequired.add(url);
  else config.accountRequired.delete(url);
}

export async function loadConfig(): Promise<ServerConfig> {
  const fallback: ServerConfig = { registration: true, calls: false, e2ee: false, minPasswordLength: 1, passwordReset: false, accountRequired: new Set() };
  try {
    const response = await fetch('/config.json', { cache: 'no-cache', credentials: 'omit' });
    if (!response.ok) return fallback;
    const raw = (await response.json()) as Record<string, unknown>;
    const config: ServerConfig = {
      registration: raw.registration !== false,
      calls: raw.calls === true,
      e2ee: raw.e2ee === true,
      minPasswordLength: typeof raw.min_password_length === 'number' ? Math.max(1, raw.min_password_length) : 1,
      passwordReset: raw.password_reset === true,
      accountRequired: new Set(),
    };
    if (typeof raw.network === 'string') config.network = raw.network;
    if (typeof raw.server === 'string') config.server = raw.server;
    if (typeof raw.version === 'string') config.version = raw.version;
    if (typeof raw.filehost === 'string') config.filehost = raw.filehost;
    if (typeof raw.email_verification === 'boolean') config.emailVerification = raw.email_verification;
    if (typeof raw.passkeys === 'boolean') config.passkeys = raw.passkeys;
    if (typeof raw.websocket_path === 'string') {
      const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
      config.websocketUrl = `${scheme}//${location.host}${raw.websocket_path}`;
      if (raw.account_required === true) config.accountRequired.add(config.websocketUrl);
    }
    return config;
  } catch {
    return fallback;
  }
}
