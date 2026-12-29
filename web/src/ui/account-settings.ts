/** Settings for the account: password, e-mail address, other devices and
 * deletion. */

import { type Outcome, changeEmail, changePassword, currentEmail, deleteAccount, endLogins, minPasswordLength, ownDevices, verifyEmail } from '../account';
import { i18n, t } from '../i18n';
import type { Chat } from '../state';
import { type Scope, h, icon } from './dom';

/** What the page has to do after a change to the account. */
export interface AccountEvents {
  /** The login tokens of this account have ended, this browser's too.
   * `password`: the new one, if it was changed. */
  loginsEnded: (password?: string) => void;
  /** The account is gone: forget it and go back to the login screen. */
  deleted: () => void;
}

/** A form with one button that says how it went. `act` gives the text for
 * success, or null for none. */
function requestForm(fields: Node[], button: HTMLButtonElement, act: () => Promise<Outcome>, done: (code: string) => string): HTMLElement {
  const status = h('p', { class: 'muted small', role: 'status' });
  const error = h('p', { class: 'field-error', role: 'alert', hidden: true });
  const form = h(
    'form',
    {
      class: 'account-form',
      onsubmit: async (e: Event) => {
        e.preventDefault();
        if (!form.reportValidity()) return;
        button.disabled = true;
        status.textContent = '';
        error.hidden = true;
        const outcome = await act();
        button.disabled = false;
        if (outcome.refused !== undefined) {
          error.textContent = outcome.refused;
          error.hidden = false;
        } else {
          status.textContent = done(outcome.done);
        }
      },
    },
    ...fields,
    error,
    status,
    h('div', { class: 'row' }, button),
  );
  return form;
}

const field = (input: HTMLInputElement, label: string): HTMLElement => h('div', { class: 'field' }, h('label', { for: input.id }, label), input);
const secret = (id: string, autocomplete: string): HTMLInputElement => h('input', { id, type: 'password', required: true, autocomplete });

/** Two fields for a new password; the second must repeat the first. */
export function newPassword(id: string, min: number): { fields: HTMLElement[]; value: () => string; clear: () => void } {
  const first = secret(id, 'new-password');
  if (min > 1) first.setAttribute('minlength', String(min));
  const again = secret(`${id}-again`, 'new-password');
  const check = () => again.setCustomValidity(again.value && again.value !== first.value ? t('upgrade.mismatch') : '');
  for (const input of [first, again]) input.addEventListener('input', check);
  const label = min > 1 ? t('account.newPasswordMin', { min }) : t('account.newPassword');
  return {
    fields: [field(first, label), field(again, t('upgrade.confirm'))],
    value: () => first.value,
    clear: () => {
      first.value = again.value = '';
    },
  };
}

export function accountSettings(scope: Scope, chat: Chat, events: AccountEvents): HTMLElement {
  const { client } = chat;
  const account = client.account.peek() ?? '';
  let alive = true;
  scope.onCleanup(() => (alive = false));

  // ----- password
  const old = secret('account-old', 'current-password');
  const next = newPassword('account-new', minPasswordLength(client));
  // (For password managers: whose password it is.)
  const user = h('input', { type: 'text', autocomplete: 'username', value: account, hidden: true, tabindex: '-1', 'aria-hidden': 'true' });
  const passwordForm = requestForm(
    [user, field(old, t('account.oldPassword')), ...next.fields],
    h('button', { type: 'submit' }, t('account.changePassword')),
    () => changePassword(client, old.value, next.value()),
    () => {
      events.loginsEnded(next.value());
      old.value = '';
      next.clear();
      return t('account.passwordChanged');
    },
  );

  // ----- e-mail
  const now = h('p', { class: 'muted' }, t('account.emailLoading'));
  const showEmail = async () => {
    const address = await currentEmail(client);
    if (alive) now.textContent = address ? t('account.emailNow', { address }) : t('account.emailNone');
  };
  void showEmail();
  const email = h('input', { id: 'account-email', type: 'email', autocomplete: 'email' });
  const code = h('input', { id: 'account-code', required: true, autocomplete: 'one-time-code', autocapitalize: 'off', spellcheck: 'false' });
  const codeForm = requestForm(
    [field(code, t('login.code'))],
    h('button', { type: 'submit' }, t('login.verify')),
    () => verifyEmail(client, account, code.value.trim()),
    () => {
      code.value = '';
      void showEmail();
      return t('account.emailChanged');
    },
  );
  codeForm.hidden = true;
  const emailForm = requestForm(
    [field(email, t('account.newEmail'))],
    h('button', { type: 'submit' }, t('account.changeEmail')),
    () => changeEmail(client, email.value.trim()),
    (outcome) => {
      if (outcome === 'VERIFICATION_REQUIRED') {
        codeForm.hidden = false;
        code.focus();
        return t('account.emailCode', { address: email.value.trim() });
      }
      codeForm.hidden = true;
      email.value = '';
      void showEmail();
      return t('account.emailChanged');
    },
  );

  // ----- devices
  const devices = h('ul', { class: 'device-list', 'aria-label': t('account.connected') });
  devices.hidden = true;
  const when = (time: number) => new Date(time).toLocaleString(i18n.$locale.peek(), { dateStyle: 'medium', timeStyle: 'short' });
  const showDevices = () => {
    if (!client.has('obby.world/whois')) return;
    void ownDevices(client).then((list) => {
      if (!alive) return;
      devices.hidden = !list.length;
      devices.replaceChildren(
        ...list.map((d) =>
          h(
            'li',
            {},
            icon(d.secure ? 'shield' : 'unlock'),
            h(
              'div',
              {},
              h('strong', {}, d.here ? t('account.thisDevice') : t('account.lastActive', { time: when(d.active) })),
              h('p', { class: 'muted small' }, t(d.secure ? 'account.connectedSecurely' : 'account.connectedPlain', { address: d.address, time: when(d.since) })),
            ),
          ),
        ),
      );
    });
  };
  const logins = requestForm([h('p', { class: 'muted' }, t('account.devicesHelp'))], h('button', { type: 'submit' }, icon('logout'), t('account.endLogins')), () => endLogins(client), () => {
    events.loginsEnded();
    return t('account.loginsEnded');
  });

  // ----- deletion
  const confirmation = secret('account-drop', 'current-password');
  const drop = requestForm(
    [h('p', { class: 'muted' }, t('account.deleteHelp', { account })), field(confirmation, t('account.oldPassword'))],
    h('button', { type: 'submit', class: 'danger' }, icon('trash'), t('account.delete')),
    async () => (confirm(t('account.deleteConfirm', { account })) ? deleteAccount(client, confirmation.value) : { done: '' }),
    (outcome) => {
      if (outcome) events.deleted();
      return '';
    },
  );

  const part = (id: string, title: string, ...content: HTMLElement[]) => h('details', { class: 'account-part', id }, h('summary', {}, title), ...content);
  const devicesPart = part('account-devices', t('account.devices'), devices, logins);
  // Asked for on each opening: devices come and go.
  devicesPart.addEventListener('toggle', () => {
    if ((devicesPart as HTMLDetailsElement).open) showDevices();
  });
  return h(
    'section',
    { class: 'settings-section', 'aria-labelledby': 'account-heading' },
    h('h3', { id: 'account-heading', tabindex: '-1' }, icon('user'), t('account.heading')),
    part('account-password', t('account.changePassword'), passwordForm),
    part('account-mail', t('account.changeEmail'), now, emailForm, codeForm),
    devicesPart,
    part('account-delete', t('account.delete'), drop),
  );
}
