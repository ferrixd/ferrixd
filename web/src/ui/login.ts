/**
 * The login screen: a nick without an account, account login (SASL), or in-client account
 * registration (`draft/account-registration`).
 */

import { signal } from '@bquery/bquery/reactive';

import { t } from '../i18n';
import type { ServerConfig } from '../config';
import { resetPassword, verifyBefore } from '../account';
import { passkeySupported } from '../passkey';
import { newPassword } from './account-settings';
import { Scope, h, icon } from './dom';

export interface LoginResult {
  url: string;
  nick: string;
  account?: string;
  password?: string;
  /** Log in with a passkey instead of a password. */
  passkey?: boolean;
  /** Register this account (with this e-mail or `*`) once connected. */
  register?: { email: string };
  remember: boolean;
  /** `password` is a saved login token, not something the user typed. */
  fromToken?: boolean;
  /** Already a retry with a token another tab saved (tried only once). */
  retried?: boolean;
  /** Without an account: reconnect with this nick on the next visit. */
  autoConnect?: boolean;
}

export interface SavedLogin {
  url?: string;
  nick?: string;
  account?: string;
  /** A login token ("stay logged in"), never the password. */
  token?: string;
  /** Stored by older versions; read once to trade it for a token. */
  password?: string;
  passkey?: boolean;
  /** Without an account: reconnect with this nick on the next visit. */
  autoConnect?: boolean;
}

/** Whether `nick` is a valid IRC nickname (RFC 2812, as ferrixd checks it):
 * ASCII letters and `[]\`_^{|}` first, then also digits and `-`. */
export function validNick(nick: string, max = 30): boolean {
  return nick.length > 0 && nick.length <= max && /^[A-Za-z[\]\\`_^{|}][A-Za-z0-9[\]\\`_^{|}-]*$/.test(nick);
}

export type Mode = 'nick' | 'account' | 'register';

export function loginView(
  scope: Scope,
  config: ServerConfig,
  saved: SavedLogin,
  error: () => string | null,
  /** With a promise, the form waits for its end: no other attempt meanwhile. */
  submit: (result: LoginResult) => void | Promise<void>,
  /** Offered after a connection failed before the saved login token was
   * checked: tries again with it, no password needed. */
  retrySaved?: () => void,
  initialMode?: Mode,
): HTMLElement {
  const mode = signal<Mode>(saved.account ? 'account' : 'nick');
  /** Where the login screen opens: the account tab for "Log in" from a
   * session without an account. */
  if (initialMode) mode.value = initialMode;
  const id = (name: string) => `login-${name}`;

  const field = (name: string, label: string, input: HTMLInputElement) =>
    h('div', { class: 'field' }, h('label', { for: id(name) }, label), input);

  const url = h('input', {
    id: id('url'),
    type: 'url',
    required: true,
    value: saved.url ?? config.websocketUrl ?? '',
    placeholder: 'wss://irc.example.org/irc',
    autocomplete: 'url',
  });
  // What a server requires counts for its address only.
  const address = signal(url.value.trim());
  url.addEventListener('input', () => (address.value = url.value.trim()));
  const accountOnly = () => config.accountRequired.has(address.value);
  scope.effect(() => {
    if (accountOnly() && mode.peek() === 'nick') mode.value = 'account';
  });
  const nick = h('input', {
    id: id('nick'),
    required: true,
    maxlength: 30,
    value: saved.nick ?? '',
    autocomplete: 'nickname',
    autocapitalize: 'off',
    spellcheck: 'false',
    'aria-describedby': id('nick-hint'),
  });
  // Checked here, so a nick the server would refuse is caught before
  // connecting (and explained), not after a round trip.
  const nickHint = h('p', { class: 'field-error', id: id('nick-hint'), hidden: true }, t('login.nickHint'));
  const checkNick = () => {
    const bad = Boolean(nick.value.trim()) && !validNick(nick.value.trim());
    nick.setCustomValidity(bad ? t('login.nickHint') : '');
    nick.setAttribute('aria-invalid', String(bad));
    nickHint.hidden = !bad;
  };
  nick.addEventListener('input', checkNick);
  checkNick();
  const account = h('input', {
    id: id('account'),
    value: saved.account ?? '',
    autocomplete: 'username',
    autocapitalize: 'off',
    spellcheck: 'false',
  });
  const password = h('input', {
    id: id('password'),
    type: 'password',
    autocomplete: 'current-password',
  });
  const email = h('input', { id: id('email'), type: 'email', autocomplete: 'email' });
  const remember = h('input', { id: id('remember'), type: 'checkbox', checked: Boolean(saved.token || saved.password || saved.autoConnect) });
  const rememberLabel = h('label', { for: id('remember') });

  const serverField = field('url', t('login.server'), url);
  if (config.websocketUrl) serverField.hidden = true;
  const nickField = field('nick', t('login.nick'), nick);
  nickField.append(nickHint);
  const noAccountHint = h('p', { class: 'hint login-hint' }, icon('user'), h('span', {}, t('login.noAccountHint')));
  const accountHint = h('p', { class: 'hint login-hint' }, icon('user'), h('span', {}, t('login.accountRequired')));
  const accountField = field('account', t('login.account'), account);
  const passwordField = field('password', t('login.password'), password);
  const emailField = field('email', t('login.email'), email);
  const forgot = h('button', { type: 'button', class: 'link forgot', onclick: () => {
    if (!url.reportValidity()) return;
    const reset = resetView(url.value.trim(), account.value.trim(), config.minPasswordLength, (name) => {
      reset.replaceWith(view);
      if (!name) return;
      account.value = name;
      password.value = '';
      password.focus();
    });
    view.replaceWith(reset);
    reset.querySelector('input')?.focus();
  } }, t('account.forgot'));
  // For whoever left the screen for it: an account cannot log in before.
  const enterCode = h('button', { type: 'button', class: 'link forgot enter-code', onclick: () => {
    if (!url.reportValidity() || !account.reportValidity()) return;
    const [server, name] = [url.value.trim(), account.value.trim()];
    const leave = (field: HTMLElement) => {
      // (Left already when the answer came.)
      if (!step.view.isConnected) return;
      step.view.replaceWith(view);
      field.focus();
    };
    const step = verifyView(
      name,
      async (code) => {
        const { refused } = await verifyBefore(server, name, code);
        if (refused === undefined) leave(password);
        else step.fail(refused);
      },
      () => leave(enterCode),
    );
    view.replaceWith(step.view);
    step.view.querySelector('input')?.focus();
  } }, t('login.enterCode'));

  scope.effect(() => {
    const m = mode.value;
    nickField.hidden = m === 'register';
    accountField.hidden = m === 'nick';
    passwordField.hidden = m === 'nick';
    emailField.hidden = m !== 'register';
    account.required = m !== 'nick';
    password.required = m !== 'nick';
    nick.required = m !== 'register';
    // Registration takes the nick from the account name: the hidden field
    // (and an error left on it) must not block the form.
    nick.disabled = m === 'register';
    password.minLength = m === 'register' ? config.minPasswordLength : 0;
    passwordField.firstElementChild!.textContent = m === 'register' && config.minPasswordLength > 1 ? t('account.passwordMin', { min: config.minPasswordLength }) : t('login.password');
    forgot.hidden = m !== 'account' || !config.passwordReset;
    enterCode.hidden = m !== 'account' || !(config.emailVerification ?? accountOnly());
    accountHint.hidden = !accountOnly();
    password.autocomplete = m === 'register' ? 'new-password' : 'current-password';
    noAccountHint.hidden = m !== 'nick';
    rememberLabel.textContent = m === 'nick' ? t('login.autoConnect') : t('login.remember');
  });

  const errorBox = h('p', { class: 'error', role: 'alert' });
  scope.effect(() => {
    const e = error();
    errorBox.textContent = e ?? '';
    errorBox.hidden = !e;
  });

  const submitButton = h('button', { type: 'submit', class: 'primary block' });
  let waiting = false;
  const wait = (on: boolean) => {
    waiting = form.inert = submitButton.disabled = on;
  };
  const attempt = (result: LoginResult) => {
    if (waiting) return;
    const end = submit(result);
    if (!end) return;
    wait(true);
    void end.finally(() => wait(false));
  };
  // Passkey login: the account is optional (the authenticator offers the
  // passkeys it holds for this site); the nick defaults to the account.
  const passkeyButton = h(
    'button',
    {
      type: 'button',
      class: 'passkey-button block',
      onclick: () => {
        if (!url.reportValidity()) return;
        const acct = account.value.trim();
        const n = nick.value.trim() || acct;
        if (!n) {
          nick.required = true;
          nick.reportValidity();
          return;
        }
        attempt({ url: url.value.trim(), nick: n, ...(acct ? { account: acct } : {}), passkey: true, remember: remember.checked });
      },
    },
    icon('key'),
    t('login.passkey'),
  );
  const divider = h('div', { class: 'divider', role: 'separator' }, h('span', {}, t('login.or')));
  const canPasskey = passkeySupported() && config.passkeys !== false;
  scope.effect(() => {
    const show = canPasskey && mode.value === 'account';
    passkeyButton.hidden = !show;
    divider.hidden = !show;
  });
  scope.text(submitButton, () => (mode.value === 'register' ? t('login.registerButton') : t('login.connect')));

  const tab = (m: Mode, label: string) => {
    const b = h('button', { type: 'button', role: 'tab', id: id(`tab-${m}`), 'aria-controls': id('panel'), onclick: () => (mode.value = m) }, label);
    scope.attr(b, 'aria-selected', () => String(mode.value === m));
    scope.attr(b, 'tabindex', () => (mode.value === m ? '0' : '-1'));
    return b;
  };
  const guest = tab('nick', t('login.noAccount'));
  scope.effect(() => {
    guest.hidden = accountOnly();
  });
  const tabs = h('div', { class: 'tabs', role: 'tablist' }, guest, tab('account', t('login.useAccount')));
  if (config.registration) tabs.append(tab('register', t('login.register')));
  // Arrow keys move between the tabs (the ARIA tabs pattern).
  tabs.addEventListener('keydown', (e) => {
    const step = e.key === 'ArrowRight' ? 1 : e.key === 'ArrowLeft' ? -1 : 0;
    if (!step) return;
    e.preventDefault();
    const all = [...tabs.querySelectorAll<HTMLButtonElement>('[role=tab]:not([hidden])')];
    const next = all[(all.findIndex((b) => b.getAttribute('aria-selected') === 'true') + step + all.length) % all.length];
    next?.click();
    next?.focus();
  });

  const form = h(
    'form',
    {
      class: 'card login',
      id: id('panel'),
      onsubmit: (e: Event) => {
        e.preventDefault();
        const m = mode.peek();
        const result: LoginResult = {
          url: url.value.trim(),
          nick: m === 'register' ? account.value.trim() : nick.value.trim() || account.value.trim(),
          remember: remember.checked,
        };
        if (m === 'nick' && remember.checked) result.autoConnect = true;
        if (m !== 'nick') {
          result.account = account.value.trim();
          result.password = password.value;
        }
        if (m === 'register') result.register = { email: email.value.trim() || '*' };
        attempt(result);
      },
    },
    h('div', { class: 'brand' }, h('img', { src: '/icon.svg', alt: '', width: 48, height: 48 }), h('div', {}, h('h1', {}, t('login.heading', { network: config.network ?? 'IRC' })), h('p', { class: 'muted' }, t('login.tagline')))),
    tabs,
    noAccountHint,
    accountHint,
    serverField,
    nickField,
    accountField,
    passwordField,
    forgot,
    enterCode,
    emailField,
    h('div', { class: 'field inline' }, remember, rememberLabel),
    errorBox,
    retrySaved ? h('button', { type: 'button', class: 'block', onclick: () => waiting || retrySaved() }, t('login.retrySaved')) : null,
    submitButton,
    divider,
    passkeyButton,
    h('p', { class: 'login-foot muted small' }, icon('shield'), t('login.secure')),
  );
  const view = h('main', { class: 'login-screen' }, h('div', { class: 'login-art', 'aria-hidden': 'true' }), form);
  return view;
}

/** For a forgotten password: ask for a code by e-mail, then set a new
 * password with it. `leave` gets the account once that is done. */
function resetView(url: string, name: string, min: number, leave: (account: string | null) => void): HTMLElement {
  const account = h('input', { id: 'reset-account', required: true, value: name, autocomplete: 'username', autocapitalize: 'off', spellcheck: 'false', pattern: '\\S+' });
  const code = h('input', { id: 'reset-code', autocomplete: 'one-time-code', autocapitalize: 'off', spellcheck: 'false', pattern: '\\s*\\S+\\s*' });
  const next = newPassword('reset-password', min);
  const second = h('fieldset', { class: 'plain', hidden: true, disabled: true }, h('div', { class: 'field' }, h('label', { for: 'reset-code' }, t('login.code')), code), ...next.fields);
  code.required = true;
  const help = h('p', { role: 'status' }, t('account.resetHelp'));
  const error = h('p', { class: 'error', role: 'alert', hidden: true });
  const submit = h('button', { type: 'submit', class: 'primary block' }, t('account.resetSend'));
  const form = h(
    'form',
    {
      class: 'card login',
      onsubmit: async (e: Event) => {
        e.preventDefault();
        submit.disabled = true;
        error.hidden = true;
        const who = account.value.trim();
        const last = !second.hidden;
        const outcome = await (last ? resetPassword(url, who, code.value.trim(), next.value()) : resetPassword(url, who));
        submit.disabled = false;
        if (outcome.refused !== undefined) {
          error.textContent = outcome.refused;
          error.hidden = false;
        } else if (last) {
          leave(who);
        } else {
          help.textContent = t('account.resetSent', { account: who });
          second.hidden = second.disabled = false;
          account.readOnly = true;
          submit.textContent = t('account.resetSave');
          code.focus();
        }
      },
    },
    h('h1', {}, t('account.resetHeading')),
    help,
    h('div', { class: 'field' }, h('label', { for: 'reset-account' }, t('login.account')), account),
    second,
    error,
    submit,
    h('button', { type: 'button', class: 'link', onclick: () => leave(null) }, t('account.resetBack')),
  );
  return h('main', { class: 'login-screen' }, form);
}

export interface VerifyView {
  view: HTMLElement;
  /** The code was refused. */
  fail: (message: string) => void;
  /** There will be no code, and there is no account: only `later` is left. */
  undelivered: () => void;
}

/** The e-mail verification step after `REGISTER … VERIFICATION_REQUIRED`. */
export function verifyView(account: string, submit: (code: string) => void, later: () => void): VerifyView {
  const code = h('input', { id: 'verify-code', required: true, autocomplete: 'one-time-code', inputmode: 'text' });
  // The server's refusal (a wrong code, say): the code can be entered again.
  const error = h('p', { class: 'error', role: 'alert', hidden: true });
  const view = h(
    'main',
    { class: 'login-screen' },
    h(
      'form',
      {
        class: 'card login',
        onsubmit: (e: Event) => {
          e.preventDefault();
          error.hidden = true;
          submit(code.value.trim());
        },
      },
      h('h1', {}, t('login.verifyHeading')),
      h('p', {}, t('login.verifyText', { account })),
      h('div', { class: 'field' }, h('label', { for: 'verify-code' }, t('login.code')), code),
      error,
      h('button', { type: 'submit', class: 'primary' }, t('login.verify')),
      h('button', { type: 'button', class: 'link', onclick: later }, t('login.verifyLater')),
    ),
  );
  const fail = (message: string) => {
    error.textContent = message;
    error.hidden = false;
    code.select();
  };
  const undelivered = () => {
    const back = h('button', { type: 'button', class: 'primary', onclick: later }, t('login.undeliveredBack'));
    view.firstElementChild?.replaceChildren(h('h1', {}, t('login.undeliveredHeading')), h('p', { class: 'error', role: 'alert' }, t('login.undelivered', { account })), back);
    back.focus();
  };
  return { view, fail, undelivered };
}
