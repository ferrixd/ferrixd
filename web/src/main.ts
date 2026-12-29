/**
 * Web client entry point: theme and locale, server discovery, the login
 * flow (nick only / SASL / in-client registration with e-mail verification),
 * then the chat shell. Registers the service worker for the PWA shell.
 */

import { effect, signal } from '@bquery/bquery/reactive';

import './styles.css';
import { isUndelivered, registerBefore, verifyBefore } from './account';
import { loadConfig, noteAccountRequired } from './config';
import { clearDrafts } from './drafts';
import { finishDrops } from './e2ee/drop';
import { forgetEncryption } from './encryption';
import { setTrustedOrigins } from './trust';
import { i18n, t } from './i18n';
import { watchInstall } from './install';
import { CallManager } from './calls/manager';
import { type Credentials, IrcClient } from './irc/client';
import type { Message } from './irc/message';
import { assertPasskey } from './passkey';
import { forgetRevocations, LateRevocations, pendingRevocationTokens, rememberRevocation, retryRevocations, revokeKnownTokens, revokeLoginToken, revokeUploadTokens } from './logout';
import { logoutPush, syncPush } from './webpush';
import { Chat } from './state';
import { appView, applyTheme, markdownEnabled, theme } from './ui/app';
import { Scope, h } from './ui/dom';
import { previewText } from './ui/format';
import { forgetPeople } from './remember';
import { notify } from './notify';
import { type LoginResult, type Mode, type SavedLogin, type VerifyView, loginView, verifyView } from './ui/login';
import { PushOpener, validTarget } from './pushopen';
import { type RegisterOp, RegisterQueue } from './register';
import { hasUnsent } from './ui/messages';
import { UpdateWatcher, buildOf, pageBusy, updatePrompt } from './update';

const root = document.getElementById('app') ?? document.body;
let screen = new Scope();

const updates = new UpdateWatcher(buildOf(document.head.innerHTML));
/** The chat on screen, for what a reload would interrupt. */
let session: { chat: Chat; calls: CallManager } | null = null;

/** Whether an offer to reload would come at a bad time. Sent messages may
 * still wait in the client's paced queue. */
function busyNow(): boolean {
  const { chat, calls } = session ?? {};
  return Boolean(calls && (calls.call.peek() || calls.ringing.peek().length)) || Boolean(chat && (chat.client.queued > 0 || hasUnsent(chat.buffers.peek()))) || pageBusy();
}

function show(build: (scope: Scope) => HTMLElement): void {
  screen.dispose();
  screen = new Scope();
  root.replaceChildren(build(screen));
}

function savedLogin(): SavedLogin {
  try {
    return JSON.parse(localStorage.getItem('ferrix.login') ?? '{}') as SavedLogin;
  } catch {
    return {};
  }
}

/** Store (or forget) the login; `false` if the storage refused. */
function saveLogin(login: SavedLogin | null): boolean {
  try {
    if (login) localStorage.setItem('ferrix.login', JSON.stringify(login));
    else localStorage.removeItem('ferrix.login');
    return true;
  } catch {
    return false;
  }
}

/** Whether the browser storage takes a write the size of a saved login
 * right now (a separate key: other tabs watch the login itself). */
function storageWritable(): boolean {
  try {
    localStorage.setItem('ferrix.probe', JSON.stringify({ ...savedLogin(), token: 'x'.repeat(64) }));
    localStorage.removeItem('ferrix.probe');
    return true;
  } catch {
    return false;
  }
}

/** The saved login token, if it belongs to this server and account. */
function savedTokenFor(url: string, account: string | null | undefined): string | undefined {
  const saved = savedLogin();
  if (!saved.token || saved.url !== url || !account) return undefined;
  return saved.account?.toLowerCase() === account.toLowerCase() ? saved.token : undefined;
}

/** The login token to keep in this browser when logging in with `login`
 * (`usingToken`: with a token rather than a password). */
function rememberedToken(login: LoginResult, usingToken: boolean): { token?: string } {
  if (!login.remember) return {};
  // A password login with "Remember me" keeps the token saved for this
  // server and account until it has a replacement (see the LOGINTOKEN
  // note below, which revokes the old one): a mistyped password must not
  // cost the working token.
  const token = usingToken ? login.password : savedTokenFor(login.url, login.account);
  if (!token) return {};
  // Another tab may have replaced the token since this one read it (a
  // renewal revokes the old one): the stored token wins over ours.
  const stored = savedLogin();
  return { token: stored.token && stored.url === login.url && stored.account === login.account ? stored.token : token };
}

/** What to log in with; nothing for a guest, or before registering. */
function credentialsOf(login: LoginResult, usingToken: boolean): Credentials | undefined {
  if (login.passkey) return { account: login.account ?? '', passkey: true };
  if (!login.account || !login.password || login.register) return undefined;
  return { account: login.account, password: login.password, ...(usingToken ? { token: true } : {}) };
}

/** Keep `--app-height` equal to the visual viewport, so the composer stays
 * above the on-screen keyboard on mobile. */
function trackViewport(): void {
  const vv = window.visualViewport;
  const update = () => document.documentElement.style.setProperty('--app-height', `${vv?.height ?? window.innerHeight}px`);
  vv?.addEventListener('resize', update);
  window.addEventListener('resize', update);
  update();
}

/** The verification step of an in-client registration. Its screen stays
 * open until the server confirms the code, so a wrong one can be entered
 * again (or left for later); the account whose code is still to be
 * entered is offered again (in the sidebar) until then. */
function verificationFlow(client: IrcClient, showApp: () => void) {
  let open: VerifyView | null = null;
  const pending = signal<string | null>(null);
  const leave = () => {
    if (!open) return;
    open = null;
    showApp();
  };
  const ask = (account: string) =>
    show(() => {
      pending.value = account;
      const view = verifyView(
        account,
        (code) => {
          try {
            // Not sent (no connection): the code can be sent again once it is back.
            if (!client.send('VERIFY', [account, code])) view.fail(t('upgrade.offline'));
          } catch (err) {
            view.fail(err instanceof Error ? err.message : String(err));
          }
        },
        leave,
      );
      open = view;
      return view.view;
    });
  return {
    account: () => pending.value,
    /** Back to the screen left for later. */
    resume: () => {
      const account = pending.peek();
      if (account) ask(account);
    },
    /** The server's answers to the verification step (`account`: the one registered). */
    answer: (msg: Message, account: string | null | undefined) => {
      if (msg.command === 'REGISTER' && msg.params[0] === 'VERIFICATION_REQUIRED' && account) ask(account);
      if (isUndelivered(msg)) {
        // (Not when it was about a new address of an account in use.)
        const waiting = pending.peek();
        if (!waiting || client.fold(waiting) !== client.fold(msg.params[2] ?? '')) return;
        pending.value = null;
        open?.undelivered();
      } else if (msg.command === 'FAIL' && msg.params[0] === 'VERIFY') open?.fail(msg.params.at(-1) ?? '');
      if (msg.command === 'VERIFY' && msg.params[0] === 'SUCCESS') {
        pending.value = null;
        leave();
      }
    },
  };
}

/** Clicked notifications' conversations, opened once a client is
 * welcomed (the login screen was showing, or the tab was opened for it). */
const pushOpener = new PushOpener(takeOpenTarget());

/** The `#open=<target>` a notification opened this tab with, if any. */
function takeOpenTarget(): string | null {
  const match = /^#open=(.+)$/.exec(location.hash);
  if (!match?.[1]) return null;
  history.replaceState(history.state, '', location.pathname + location.search);
  try {
    return validTarget(decodeURIComponent(match[1]));
  } catch {
    return null;
  }
}


async function main(): Promise<void> {
  applyTheme(theme.peek());
  document.documentElement.lang = i18n.$locale.peek();
  trackViewport();
  // What a logout before this page had no time for.
  void finishDrops();
  const config = await loadConfig();
  setTrustedOrigins(config.filehost);
  const network = config.network ?? 'IRC';
  document.title = `${network} · ${t('app.title')}`;

  let loginError: string | null = null;
  // A logout whose token revocation the server did not confirm says so on
  // the login screen it reloads to.
  try {
    loginError = sessionStorage.getItem('ferrix.logoutError');
    sessionStorage.removeItem('ferrix.logoutError');
  } catch {
    // Without session storage the warning is lost with the reload.
  }
  // A remembered login whose connection failed before the server checked
  // its token: offered again as is (the token was not rejected).
  let retryLogin: LoginResult | null = null;
  const showLogin = (mode?: Mode, fields = savedLogin()) => {
    const retry = retryLogin;
    retryLogin = null;
    show((scope) =>
      loginView(scope, config, fields, () => loginError, (result) => (result.register && config.accountRequired.has(result.url) ? registerFirst(result) : start(result)), retry ? () => {
        // The token another tab saved meanwhile, if any, is the one to use.
        const token = savedTokenFor(retry.url, retry.account);
        start(token ? { ...retry, password: token, retried: false } : retry);
      } : undefined, mode),
    );
  };

  /** Where nobody can connect without an account, it is registered (and its
   * e-mail address confirmed) before connecting. */
  let registeringFirst = false;
  const registerFirst = async ({ register, ...login }: LoginResult) => {
    const { url, account, password } = login;
    if (registeringFirst || !register || !account || !password) return;
    registeringFirst = true;
    const done = new AbortController();
    let view: VerifyView | null = null;
    let undelivered = false;
    const tell = () => {
      undelivered = true;
      view?.undelivered();
    };
    const outcome = await registerBefore(url, account, register.email, password, { tell, until: done.signal });
    registeringFirst = false;
    if (outcome.refused !== undefined) {
      loginError = outcome.refused;
      showLogin('register', { ...savedLogin(), url, account });
      return;
    }
    if (outcome.done !== 'VERIFICATION_REQUIRED') return start(login);
    // Also if it was not so when the page was loaded (`REHASH`): the login
    // screen has to take a code that is left for later.
    config.emailVerification = true;
    show((scope) => {
      scope.onCleanup(() => done.abort());
      const step = verifyView(
        account,
        async (code) => {
          const { refused } = await verifyBefore(url, account, code);
          // (Left for later meanwhile: the login screen is there.)
          if (done.signal.aborted) return;
          if (refused === undefined) start(login);
          else step.fail(refused);
        },
        () => showLogin(undelivered ? 'register' : 'account', { ...savedLogin(), url, account }),
      );
      view = step;
      // (It can fail as soon as it was tried.)
      if (undelivered) step.undelivered();
      return step.view;
    });
  };

  const start = (login: LoginResult) => {
    const client = new IrcClient();
    const chat = new Chat(client);
    const calls = new CallManager(client);
    session = { chat, calls };
    calls.ignores = (nick) => chat.ignored.has(nick);
    // A nick chosen while connected is the one to come back with.
    effect(() => {
      const nick = client.chosenNick.value;
      if (!nick || login.nick === nick) return;
      login.nick = nick;
      const saved = savedLogin();
      if (saved.url === login.url) saveLogin({ ...saved, nick });
    });
    let welcomed = false;
    let pendingRegister = login.register ? { ...login.register } : null;
    client.passkeyAsserter = (request) => assertPasskey(request);
    const passkey = login.passkey ? { passkey: true } : {};
    // "Stay logged in" keeps a login token, never the password: the token is
    // fetched once logged in (see below) and can be revoked on its own. Until
    // then a token we logged in with stays; a password is never written
    // (whatever it starts with: only a token we saved or received counts).
    const usingToken = Boolean(login.fromToken && login.password);
    const remembered = rememberedToken(login, usingToken);
    saveLogin({ url: login.url, nick: login.nick, ...(login.account ? { account: login.account } : {}), ...remembered, ...passkey, ...(login.autoConnect && !login.account ? { autoConnect: true } : {}) });
    // Another tab that logs in with the shared token renews it and revokes
    // the old one: follow it, so this tab's next reconnect uses the token
    // that still works (the storage event arrives before any reconnect).
    const onStorage = (event: StorageEvent) => {
      if (event.key !== 'ferrix.login') return;
      const creds = client.credentials;
      const saved = savedLogin();
      if (
        saved.token &&
        // Only a token for this server: another tab may use another one.
        saved.url === login.url &&
        usingToken &&
        creds?.password &&
        creds.password !== saved.token &&
        saved.account?.toLowerCase() === creds.account.toLowerCase()
      ) {
        client.setCredentials({ account: creds.account, password: saved.token, token: true });
        // This session now holds the adopted token: a logout revokes it
        // even if storage changes again before then.
        sessionToken = saved.token;
      }
    };
    // Bound to this login: an attempt that is given up (back to the login
    // screen) takes it along, a reconnect keeps it.
    window.addEventListener('storage', onStorage);
    const abandon = () => window.removeEventListener('storage', onStorage);
    // Requested on this connection / received at all: a request whose
    // answer a disconnect swallowed is sent again after the next welcome.
    let tokenRequested = false;
    let tokenReceived = false;
    // The login token this session holds (logged in with, or issued to it),
    // whether or not storage kept it: a logout revokes it in any case.
    let sessionToken: string | null = usingToken && login.password ? login.password : null;
    // Set once logout starts: no new login token is asked for, and one still
    // on its way is revoked with the others instead of being saved.
    let loggingOut = false;
    // Tokens issued while logging out: logout waits for the request still
    // out and for their revocations.
    const lateRevocations = new LateRevocations();
    const requestLoginToken = () => {
      if (loggingOut || !login.remember || tokenRequested || !client.account.peek()) return;
      // Issuing a token may evict the oldest one, which can be the token
      // saved here: with a storage that refuses writes, the replacement
      // could not be saved and the saved one would be gone. Keep it then.
      if (savedTokenFor(login.url, client.account.peek()) && !storageWritable()) return;
      tokenRequested = true;
      // The reply to this request (labelled where the server can): a
      // refusal that will not change (configured account, not logged in)
      // is shown once and not asked again; a temporary one is asked again
      // after the next welcome. The token itself arrives as a NOTE below.
      void lateRevocations.request(client).then((reply) => {
        const fail = reply.find((m) => m.command === 'FAIL' && m.params[0] === 'ACCOUNT');
        if (!fail) return;
        if (fail.params[1] === 'TEMPORARILY_UNAVAILABLE') {
          tokenRequested = false;
          return;
        }
        tokenReceived = true;
        chat.toast(t('login.tokenRefused', { reason: fail.params.at(-1) ?? fail.params[1] ?? '' }));
      });
    };

    const logout = async () => {
      loggingOut = true;
      calls.hangup();
      // Push belongs to the account: unregister it while still logged in,
      // so a shared browser stops showing this account's messages.
      const results = [await logoutPush(client)];
      // This device can no longer read: its keys go, here and there.
      const keysGone = await chat.encryption.leave();
      // End this account's upload tokens too: a logout is a logout everywhere.
      const account = client.account.peek();
      if (account) {
        // Each ahead of whatever waits for the send bucket (a logout right
        // after joining many channels), and each confirmed by the server
        // (by its labelled answer), one at a time: the connection closes
        // next.
        results.push(await revokeUploadTokens(client));
        // The login token this session holds, the one saved for this server
        // and account (another tab may keep one for another server, or save
        // a new one while this logout waits), and those an earlier logout
        // or renewal could not revoke. Each once; looked up again after
        // every revocation, so one saved meanwhile is not missed. One not
        // confirmed is reported, but not kept: after a logout no login token
        // stays in this browser (it ends on its own in 30 days).
        const revoked = new Set<string>();
        const known = () => [sessionToken, savedTokenFor(login.url, account), ...pendingRevocationTokens(login.url, account)];
        results.push(...(await revokeKnownTokens(client, known, revoked)));
        // Tokens issued meanwhile: a request still out (queued behind these
        // priority revocations) is answered first, then each is revoked.
        // A token a renewal replaced is revoked by then, or pending again
        // (and revoked next).
        results.push(...(await lateRevocations.settle()));
        results.push(...(await revokeKnownTokens(client, known, revoked)));
        forgetRevocations(login.url, account);
      }
      forgetAndLeave([...(results.every(Boolean) ? [] : [t('nav.logoutNotRevoked')]), ...(keysGone ? [] : [t('nav.logoutKeysLeft')])]);
    };

    /** The account was deleted, its devices on the server with it. */
    const accountDeleted = async () => {
      loggingOut = true;
      calls.hangup();
      forgetAndLeave((await chat.encryption.leave(false)) ? [] : [t('nav.logoutKeysLeft')]);
    };

    /** Back to the login screen, with nothing of this account left here but
     * `warnings`, to be shown there. */
    const forgetAndLeave = (warnings: readonly string[]) => {
      if (warnings.length) {
        try {
          sessionStorage.setItem('ferrix.logoutError', warnings.join(' '));
        } catch {
          // The login screen then opens without the warning.
        }
      }
      loggingOut = true;
      calls.hangup();
      abandon();
      client.disconnect();
      saveLogin({ url: login.url, nick: login.nick });
      // Ends the view first: what is still in a composer is not kept.
      screen.dispose();
      clearDrafts();
      forgetPeople();
      forgetEncryption();
      location.reload();
    };

    /** The account's tokens have ended, this browser's too (the password was
     * changed, or the logins elsewhere were ended): get new ones. */
    const renewLogin = (password?: string) => {
      const { credentials: used } = client;
      if (password && used?.password) client.setCredentials({ account: used.account, password });
      if (password && login.password) login.password = password;
      client.fetchUploadToken();
      tokenRequested = tokenReceived = false;
      requestLoginToken();
    };

    /** The way to an account without one: back to the login screen, on the
     * account tab with this nick (a reload, like a logout, so nothing of
     * this session lingers). */
    const loginWithAccount = () => {
      calls.hangup();
      abandon();
      client.disconnect();
      saveLogin({ url: login.url, nick: client.nick.peek() || login.nick });
      try {
        sessionStorage.setItem('ferrix.loginMode', 'account');
      } catch {
        // Without session storage the login screen opens on its usual tab.
      }
      location.reload();
    };

    /** Register the current nick as an account, in this session
     * (`draft/account-registration` after connecting). Resolves with the
     * server's reason when it refused, or null once registered (or once a
     * verification code was sent: the verification screen takes over). */
    // One registration at a time for the session: a second form (settings
    // reopened) must not replace the password of one still in flight.
    let registering: Promise<string | null> | null = null;
    // Each REGISTER answer is paired with the request it answers, so a
    // late answer to an abandoned attempt finishes that attempt with its
    // own password, never a newer attempt's.
    const registers = new RegisterQueue();
    // Only a request that went out waits for an answer: true once it did,
    // false when it could not (not connected, or closed before it went
    // out). Ahead of queued lines, and recorded before any answer can come.
    const sendRegister = async (op: RegisterOp, email: string): Promise<boolean> => {
      if (!(await client.sendFirst('REGISTER', [op.account, email || '*', op.password]))) return false;
      registers.sent(op);
      return true;
    };
    const registerAccount = (email: string, password: string, remember: boolean): Promise<string | null> => {
      if (registering) return Promise.resolve(t('upgrade.pending'));
      const account = client.nick.peek();
      const op: RegisterOp = { account, password, upgrade: true, remember };
      registering = new Promise((resolve) => {
        let answered = false;
        let timer: ReturnType<typeof setTimeout> | undefined;
        let giveUp: ReturnType<typeof setTimeout> | undefined;
        const answer = (error: string | null) => {
          if (answered) return;
          answered = true;
          resolve(error);
        };
        const settle = (error: string | null) => {
          off();
          offClose();
          clearTimeout(timer);
          clearTimeout(giveUp);
          registering = null;
          // Still without an account: the next login must not try these credentials
          // (unless another attempt's answer has taken them over).
          if (error && registers.release(op)) {
            delete login.account;
            delete login.password;
          }
          answer(error);
        };
        // Only the answer to this request (paired by the session handler,
        // which hears each message first) settles it.
        const off = client.onMessage((msg) => {
          if (registers.answered !== op) return;
          if (msg.command === 'REGISTER' && (msg.params[0] === 'SUCCESS' || msg.params[0] === 'VERIFICATION_REQUIRED')) settle(null);
          else if (msg.command === 'FAIL' && msg.params[0] === 'REGISTER') settle(msg.params.at(-1) ?? t('upgrade.failed'));
        });
        // A closed connection answers nothing more (the next one starts a
        // new pairing): the form is free again. The server may still have
        // created the account, so this is "no answer", not a refusal.
        const offClose = client.onClose(() => settle(t('upgrade.noAnswer')));
        void sendRegister(op, email).then((sent) => {
          // Never sent: nothing is pending, and a new try can go ahead.
          if (!sent) return settle(t('upgrade.offline'));
          // The REGISTER handlers below finish the login with these (the
          // answer comes in a later task, so they are in place by then).
          login.account = account;
          login.password = password;
          login.remember = remember;
          // Counted from when it went out. A slow answer is no refusal: the
          // server may still create the account. The form hears "no answer
          // yet"; the credentials stay so a late SUCCESS or
          // VERIFICATION_REQUIRED still finishes the login.
          timer = setTimeout(() => answer(t('upgrade.noAnswer')), 20_000);
          // Without any answer for much longer, the attempt is over.
          giveUp = setTimeout(() => settle(t('upgrade.noAnswer')), 180_000);
        });
      });
      return registering;
    };

    const openTarget = (target: string) => {
      if (!client.isChannel(target)) chat.openQuery(target);
      // A channel left since: join it again (the JOIN focuses it).
      else if (chat.find(target)) chat.select(chat.key(target));
      else chat.join(target);
    };
    const showApp = (settingsTab?: 'appearance') =>
      show((scope) =>
        appView(scope, {
          ...(settingsTab ? { settingsTab } : {}),
          relocalize: () => {
            document.title = `${network} · ${t('app.title')}`;
            showApp('appearance');
          },
          chat,
          calls,
          network,
          canUpload: () => Boolean(config.filehost && client.account.value && (client.credentials?.password || client.uploadToken.value)),
          uploadTarget: () => {
            if (!config.filehost || !client.account.value) return null;
            const creds = client.credentials;
            if (creds?.password) return { endpoint: config.filehost, auth: { account: creds.account, password: creds.password } };
            const token = client.uploadToken.value;
            return token ? { endpoint: config.filehost, auth: { token } } : null;
          },
          logout,
          open: openTarget,
          accountEvents: { loginsEnded: renewLogin, deleted: () => void accountDeleted() },
          accountOffer: {
            login: loginWithAccount,
            ...(config.registration ? { register: registerAccount } : {}),
            verification: verifying,
          },
        }),
      );

    // A notification from the service worker was clicked: show its buffer,
    // after the welcome burst so channels and history are there. A login
    // that fails first never gets here, so the target waits for the retry.
    // Every welcome (a reconnect too) opens the target that waited.
    client.onMessage((msg) => {
      if (msg.command === '376' || msg.command === '422') {
        pushOpener.ready(openTarget);
      }
    });

    /** Revoke a login token this browser no longer keeps; one the server
     * does not confirm is revoked again at the next login. */
    const endToken = (account: string, token: string) =>
      lateRevocations.replacing(
        revokeLoginToken(client, token).then((revoked) => {
          if (!revoked) rememberRevocation(login.url, account, token);
        }),
      );

    /** Save a login token the server issued for "Remember me" and end the
     * one it replaces. */
    const keepLoginToken = (token: string, account: string) => {
      const previous = savedTokenFor(login.url, account);
      // The new token is stored first; only then does the old one end,
      // so a failed write leaves the working token in place.
      sessionToken = token;
      if (saveLogin({ url: login.url, nick: login.nick, account, token, ...passkey })) {
        // Done only once it is saved: a failed write asks again after
        // the next welcome.
        tokenReceived = true;
        // Reconnects use the new token from now on.
        if (usingToken) client.setCredentials({ account, password: token, token: true });
        if (previous && previous !== token) endToken(account, previous);
      } else if (usingToken) {
        // Issuing it may have evicted the token this session logs in
        // with: keep the new one for reconnects (in memory only) rather
        // than revoke the one credential known to work.
        tokenReceived = true;
        client.setCredentials({ account, password: token, token: true });
        chat.toast(t('login.tokenNotSaved'));
      } else {
        sessionToken = null;
        endToken(account, token);
        chat.toast(t('login.tokenNotSaved'));
      }
    };

    /** A login token the server issued (`NOTE ACCOUNT LOGINTOKEN`). */
    const receiveLoginToken = (token: string, account = login.account ?? '', label?: string) => {
      lateRevocations.answered(label);
      if (loggingOut) {
        // Issued while logging out (asked for just before): never saved,
        // and revoked before the logout disconnects.
        sessionToken = token;
        lateRevocations.add(revokeLoginToken(client, token));
      } else if (login.remember) {
        keepLoginToken(token, account);
      } else {
        // Asked for by hand (`/quote`) without "Remember me": the user's to
        // keep, neither stored nor used here.
        tokenReceived = true;
      }
    };

    // Finish the login with the credentials of the request answered, even
    // one the upgrade form has stopped waiting for.
    const finishRegistration = (answered: RegisterOp) => {
      login.account = answered.account;
      login.password = answered.password;
      login.remember = answered.remember ?? login.remember;
      if (!answered.upgrade) return;
      login.autoConnect = false;
      saveLogin({ url: login.url, nick: answered.account, account: answered.account });
    };
    const verifying = verificationFlow(client, showApp);
    /** The welcome: what waited for the connection goes out. */
    const greeted = () => {
      welcomed = true;
      tokenRequested = tokenReceived;
      registers.reset();
      // Tokens an earlier logout from this account could not revoke.
      const account = client.account.peek();
      if (account) void retryRevocations(client, login.url, account, sessionToken);
      if (pendingRegister && login.account && login.password) {
        void sendRegister({ account: login.account, password: login.password, upgrade: false }, pendingRegister.email);
      }
    };
    /** Registered or verified: the server logs the session in without a 900,
     * so the account comes from the reply, before asking for a token. */
    const accountReady = (msg: Message, text: string) => {
      if (!login.account || !login.password) return;
      if (msg.command === 'REGISTER') pendingRegister = null;
      client.setCredentials({ account: login.account, password: login.password });
      client.account.value = msg.params[1] ?? login.account;
      requestLoginToken();
      chat.toast(msg.params.at(-1) ?? text);
    };
    /** The end of the MOTD: the burst (ISUPPORT, account) is complete. */
    const burstEnded = () => {
      // A reconnect: the server may have been upgraded meanwhile.
      void updates.check();
      // Renew the push subscription.
      void syncPush(client);
      requestLoginToken();
    };
    /** The answer to a registration or its verification. */
    const accountAnswer = (msg: Message) => {
      const answered = registers.take(msg);
      if (answered && msg.command === 'REGISTER') finishRegistration(answered);
      const success = msg.params[0] === 'SUCCESS';
      if (msg.command === 'REGISTER' && success) accountReady(msg, t('login.registered'));
      verifying.answer(msg, login.account);
      // (That registration is over: a reconnect does not repeat it.)
      if (isUndelivered(msg) && !client.account.peek()) pendingRegister = null;
      // (With an account already, a new e-mail address was confirmed.)
      if (msg.command === 'VERIFY' && success && !client.account.peek()) accountReady(msg, t('login.verified'));
    };
    client.onMessage((msg) => {
      const ended = msg.command === '376' || msg.command === '422';
      // (Before the welcome is complete, the list may be, too.)
      if (ended || (msg.command === '005' && welcomed)) noteAccountRequired(config, login.url, client.isupport);
      if (ended) burstEnded();
      lateRevocations.refused(msg);
      const [about, what, account, token] = msg.params;
      if (msg.command === 'NOTE' && about === 'ACCOUNT' && what === 'LOGINTOKEN' && token) receiveLoginToken(token, account, msg.tags.label);
      if (msg.command === '001') greeted();
      accountAnswer(msg);
    });

    // A failure before the first welcome (bad password, unreachable
    // server) returns to the login screen with the reason. So does a login
    // token rejected on a later reconnect (expired, revoked): the client
    // stops reconnecting then, and only a new login can go on. Ordinary
    // network failures after the welcome keep reconnecting.
    /** The connection ended for good with `error`. */
    const ended = (error: string) => {
      client.disconnect();
      // A token that no longer works (revoked, expired) is forgotten; a
      // connection that failed before the server checked it (or was told
      // to try again) keeps it, and so does a newer token another tab
      // saved meanwhile.
      const saved = savedTokenFor(login.url, login.account);
      // The token SASL actually rejected: another tab may have renewed the
      // stored one (and this tab's credentials) meanwhile.
      const used = usingToken && client.authRejected ? client.submittedSecret : null;
      abandon();
      if (used && saved === used) {
        saveLogin({ url: login.url, nick: login.nick, ...(login.account ? { account: login.account } : {}) });
      } else if (used && saved && !login.retried) {
        // Another tab renewed the token after this one was sent: try
        // once more with the one it saved, instead of asking for a
        // password that is not needed.
        start({ ...login, password: saved, fromToken: true, retried: true });
        return;
      }
      // A transport failure before SASL (server down, network gone) says
      // nothing about the token: keep it and offer to try again with it.
      if (usingToken && !client.authRejected && savedTokenFor(login.url, login.account)) retryLogin = login;
      if (client.accountRequired) {
        // Learned only now (no `config.json` of this server, or a change).
        config.accountRequired.add(login.url);
        if (login.register && !welcomed) return void registerFirst(login);
      }
      loginError = error;
      showLogin();
    };
    effect(() => {
      const state = client.state.value;
      // Disconnected: a clicked target waits for the next welcome.
      if (state !== 'connected') pushOpener.unready();
      const error = client.lastError.value;
      // (A remembered login the server asked to retry later keeps retrying.)
      const terminal = (!welcomed && !(usingToken && client.authRetry)) || (usingToken && client.authRejected) || client.accountRequired;
      if (terminal && state === 'disconnected' && error) ended(error);
    });

    // Unread count in the title; notifications for mentions and DMs.
    effect(() => {
      let unread = 0;
      for (const b of chat.buffers.value) unread += b.kind === 'server' ? 0 : b.highlights.value + (b.kind === 'query' ? b.unread.value : 0);
      document.title = `${unread ? `(${unread}) ` : ''}${network} · ${t('app.title')}`;
    });
    chat.onNotify = (buffer, line) => {
      const target = buffer.name.peek();
      void notify({
        title: buffer.kind === 'query' ? line.nick : `${line.nick} · ${target}`,
        body: line.voice ? t('voice.message') : previewText(line.text, markdownEnabled(), 200),
        // The same tag the service worker uses for a push, so a page
        // notification and a push for one conversation replace each other.
        tag: target.toLowerCase(),
        target,
      }, openTarget);
    };

    const credentials = credentialsOf(login, usingToken);
    client.connect({ url: login.url, nick: login.nick, ...(credentials ? { credentials } : {}) });
    loginError = null;
    showApp();
  };

  const saved = savedLogin();
  // A password stored by an older version logs in once more and is then
  // replaced by a token (it is not written back).
  const secret = saved.token ?? saved.password;
  let loginMode: string | null = null;
  try {
    loginMode = sessionStorage.getItem('ferrix.loginMode');
    sessionStorage.removeItem('ferrix.loginMode');
  } catch {
    // No session storage: the usual start.
  }
  if (loginMode === 'account') {
    showLogin('account');
  } else if (saved.url && saved.nick && secret && saved.account) {
    start({ url: saved.url, nick: saved.nick, account: saved.account, password: secret, remember: true, fromToken: Boolean(saved.token) });
  } else if (saved.url && saved.nick && saved.autoConnect && !saved.account && !config.accountRequired.has(saved.url)) {
    // Without an account, asked to come back with the same nick.
    start({ url: saved.url, nick: saved.nick, remember: true, autoConnect: true });
  } else {
    showLogin();
  }
}

if ('serviceWorker' in navigator && import.meta.env.PROD) {
  window.addEventListener('load', () => {
    void navigator.serviceWorker.register('/sw.js').catch(() => undefined);
  });
  navigator.serviceWorker.addEventListener('message', (event: MessageEvent<unknown>) => {
    const data = event.data as { type?: unknown; target?: unknown } | null;
    if (data?.type !== 'ferrix-open') return;
    const target = validTarget(data.target);
    if (!target) return;
    pushOpener.request(target);
    // Confirm, so the service worker does not fall back to reloading.
    event.ports[0]?.postMessage('ok');
  });
}

watchInstall();
updates.start();
updatePrompt(updates, busyNow);

void main().catch((err: unknown) => {
  root.replaceChildren(h('p', { class: 'error' }, String(err)));
});
