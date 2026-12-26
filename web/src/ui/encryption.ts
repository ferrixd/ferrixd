/**
 * Message encryption on screen: the lock of a conversation, what stands in
 * its way, who can read it, comparing keys, and the devices of the account.
 */

import { signal } from '@bquery/bquery/reactive';

import type { OwnDevice, Reader } from '../e2ee/engine';
import type { Crypt } from '../encryption';
import { t } from '../i18n';
import type { Buffer, Chat, Line } from '../state';
import { openSheet } from './dialog';
import { Scope, h, icon } from './dom';

const failed = (chat: Chat) => (err: unknown) => {
  console.warn(err);
  chat.toast(err instanceof Error && err.name === 'Error' && err.message ? err.message : t('crypt.not.error'), 'error');
};

/** The lock in the header: whether the conversation is encrypted, and the
 * way to its details. */
export function lockButton(scope: Scope, chat: Chat, active: () => Buffer): HTMLElement {
  const { encryption } = chat;
  const button = h('button', { type: 'button', class: 'icon-button lock-button', 'aria-haspopup': 'dialog', onclick: () => openEncryption(chat, active(), scope) });
  scope.effect(() => {
    const buffer = active();
    void encryption.status.value;
    const on = encryption.encrypts(buffer);
    button.hidden = !on && !encryption.available(buffer);
    button.classList.toggle('on', on);
    button.replaceChildren(icon(on ? 'lock' : 'unlock'));
    button.title = t(on ? 'crypt.on' : 'crypt.off');
    button.setAttribute('aria-label', button.title);
  });
  return button;
}

/** What the user has to know before writing here, above the text field. */
export function encryptionNote(scope: Scope, chat: Chat, buffer: Buffer): HTMLElement {
  const { encryption } = chat;
  const note = h('div', { class: 'crypt-note', role: 'status', hidden: true });
  const say = (text: string, label?: string, act?: () => void) => {
    note.hidden = false;
    note.replaceChildren(icon('alert'), h('span', {}, text), ...(label && act ? [h('button', { type: 'button', class: 'link', onclick: act }, label)] : []));
  };
  let run = 0;
  scope.effect(() => {
    const status = encryption.status.value;
    void encryption.version.value;
    void buffer.members.value;
    const mine = ++run;
    note.hidden = true;
    if (!encryption.encrypts(buffer)) return;
    const stranger = encryption.stranger(buffer);
    if (status === 'pending' || status === 'removed') say(t(`crypt.not.${status}`), t('crypt.look'), () => encryption.onSettings?.());
    else if (status === 'guest' || status === 'off' || status === 'failed' || status === 'closed') say(t(`crypt.not.${status}`));
    else if (stranger) say(t('crypt.stranger', { nick: buffer.name.peek(), account: stranger }), t('crypt.look'), () => openEncryption(chat, buffer, scope));
    else if (status === 'ready') {
      // (Not for every single one of many who join. What the server did not
      // answer is asked again: a changed key must not go unnoticed.)
      const look = (after: number, again: number) => void setTimeout(() => {
        if (mine !== run || !scope.alive) return;
        void encryption.readers(buffer).then(({ readers }) => {
          if (mine !== run || !scope.alive) return;
          const changed = readers.filter((r) => r.trust === 'changed').map((r) => r.account);
          if (changed.length) say(t(buffer.kind === 'query' ? 'crypt.changed' : 'crypt.changedSome', { account: changed.join(', ') }), t('crypt.look'), () => openEncryption(chat, buffer, scope));
        }).catch(() => look(again, Math.min(again * 2, 60_000)));
      }, after);
      look(300, 5000);
    }
  });
  return note;
}

/** The mark of a line's encryption, for its head; null without any. */
export function cryptMark(chat: Chat, buffer: Buffer, line: Line): HTMLElement | null {
  const { crypt } = line;
  if (crypt?.state === 'open') {
    const changed = crypt.trust === 'changed';
    const text = t(changed ? 'crypt.lineChanged' : crypt.trust === 'verified' ? 'crypt.lineVerified' : 'crypt.line');
    return h('span', { class: `crypt-mark${changed ? ' bad' : ''}`, role: 'img', title: text, 'aria-label': text }, icon(changed ? 'alert' : 'lock'));
  }
  // Something readable by the server among what is encrypted.
  if (!crypt && !line.redacted && chat.encryption.encrypts(buffer)) return h('span', { class: 'crypt-mark bad', role: 'img', title: t('crypt.linePlain'), 'aria-label': t('crypt.linePlain') }, icon('unlock'));
  return null;
}

/** What stands for a message that cannot be shown. */
export function cryptText(crypt: Crypt): string {
  return crypt.state === 'open' ? '' : t(`crypt.state.${crypt.state}`);
}

const trustIcon = { verified: 'shield', known: 'lock', new: 'lock', changed: 'alert', none: 'unlock' } as const;

/** The encryption of a conversation: on or off, and who can read. */
export function openEncryption(chat: Chat, buffer: Buffer, owner: Scope): void {
  const { encryption } = chat;
  openSheet(t('crypt.heading'), 'encryption', ({ scope }) => {
    const required = encryption.required(buffer);
    const toggle = h('input', { type: 'checkbox', role: 'switch', id: 'crypt-on', checked: encryption.encrypts(buffer), disabled: required });
    toggle.addEventListener('change', () => {
      const on = toggle.checked;
      if (!on && !confirm(t('crypt.offConfirm', { target: buffer.name.peek() }))) {
        toggle.checked = true;
        return;
      }
      encryption.turn(buffer, on).catch((err: unknown) => {
        toggle.checked = !on;
        failed(chat)(err);
      });
    });
    scope.effect(() => {
      void encryption.version.value;
      toggle.checked = encryption.encrypts(buffer);
    });
    const list = h('ul', { class: 'readers', 'aria-label': t('crypt.readers') });
    const note = h('p', { class: 'muted small', role: 'status' }, t('crypt.loading'));
    const row = (r: Reader) => {
      const open = h('button', { type: 'button', class: 'small-button', onclick: () => openVerify(chat, r.account, scope) }, t('crypt.compare'));
      return h('li', { class: `reader ${r.trust}` }, icon(trustIcon[r.trust]), h('span', {}, h('strong', {}, r.account), h('span', { class: 'muted small' }, t(`crypt.trust.${r.trust}`))), r.trust === 'none' ? null : open);
    };
    let run = 0;
    scope.effect(() => {
      void encryption.version.value;
      void buffer.members.value;
      const status = encryption.status.value;
      const mine = ++run;
      if (status !== 'ready') {
        list.replaceChildren();
        note.textContent = t(`crypt.not.${status}`);
        return;
      }
      void encryption.readers(buffer).then(({ readers, without }) => {
        if (mine !== run || !scope.alive) return;
        list.replaceChildren(...readers.map(row));
        const nobody = buffer.kind === 'query' ? !readers.length : false;
        note.textContent = nobody ? t('crypt.noAccount', { nick: buffer.name.peek() }) : without.length ? t('crypt.without', { nicks: without.slice(0, 20).join(', '), count: without.length }) : '';
      }).catch(() => {
        if (mine === run) note.textContent = t('crypt.not.error');
      });
    });
    const strangerNote = h('div', { class: 'hint', hidden: true });
    scope.effect(() => {
      void encryption.version.value;
      const account = encryption.stranger(buffer);
      strangerNote.hidden = !account;
      strangerNote.replaceChildren(...(account ? [icon('alert'), h('span', {}, t('crypt.stranger', { nick: buffer.name.peek(), account })), h('button', { type: 'button', onclick: () => encryption.acceptStranger(buffer) }, t('crypt.acceptStranger', { account }))] : []));
    });
    return [
      h('div', { class: 'field switch' }, toggle, h('label', { for: 'crypt-on' }, t('crypt.switch'))),
      h('p', { class: 'muted small' }, t(required ? 'crypt.requiredHelp' : 'crypt.help')),
      strangerNote,
      h('h3', {}, t('crypt.readers')),
      list,
      note,
    ];
  }, owner);
}

/** Compare the keys of `account` with one's own. */
export function openVerify(chat: Chat, account: string, owner: Scope): void {
  const { encryption } = chat;
  openSheet(t('crypt.verifyHeading', { account }), 'verify-keys', ({ scope, close }) => {
    const body = h('div', { role: 'status' }, h('p', { class: 'muted' }, t('crypt.loading')));
    const show = async () => {
      const { engine } = encryption;
      if (!engine) return;
      const known = await engine.safetyNumber(account);
      if (!scope.alive) return;
      if (!known) {
        body.replaceChildren(h('p', { class: 'hint' }, icon('alert'), t('crypt.conflict', { account })));
        return;
      }
      const trust = (verified: boolean) => () => void engine.trust(account, known.key, verified).then(close, failed(chat));
      body.replaceChildren(
        ...(known.changed ? [h('p', { class: 'hint' }, icon('alert'), t('crypt.changed', { account }))] : []),
        h('p', {}, t('crypt.verifyHelp', { account })),
        h('p', { class: 'safety-number', 'aria-label': t('crypt.safetyNumber') }, ...known.number.split(' ').map((group) => h('span', {}, group))),
        h(
          'div',
          { class: 'row' },
          known.verified
            ? h('button', { type: 'button', onclick: trust(false) }, t('crypt.unverify'))
            : h('button', { type: 'button', class: 'primary', onclick: trust(true) }, icon('check'), t('crypt.verified')),
          known.changed ? h('button', { type: 'button', onclick: trust(false) }, t('crypt.acceptUnverified')) : null,
        ),
        ...(known.verified ? [h('p', { class: 'muted small' }, t('crypt.trust.verified'))] : []),
      );
    };
    show().catch(failed(chat));
    return [body];
  }, owner);
}

/** The encryption part of the settings: this device and the others. */
export function encryptionSettings(scope: Scope, chat: Chat): HTMLElement | null {
  const { encryption } = chat;
  if (encryption.status.peek() === 'off') return null;
  const state = h('div', { role: 'status' });
  const list = h('ul', { class: 'crypt-devices', 'aria-label': t('crypt.devices') });
  const busy = signal(false);
  const act = (task: () => Promise<unknown>) => {
    if (busy.peek()) return;
    busy.value = true;
    task().catch(failed(chat)).finally(() => {
      busy.value = false;
      encryption.version.value++;
    });
  };
  const restart = () => {
    if (confirm(t('crypt.resetConfirm'))) act(async () => encryption.engine?.reset());
  };

  const deviceRow = (device: OwnDevice): HTMLElement => {
    const { engine } = encryption;
    const own = device.state === 'this';
    // (A device that waits cannot tell which of the others are right.)
    const waits = engine?.status === 'pending' && !own;
    const rename = () => {
      const name = prompt(t('crypt.renamePrompt'), device.name);
      if (name !== null) act(async () => engine?.rename(device.device, name));
    };
    const remove = () => {
      if (confirm(t('crypt.removeConfirm', { name: device.name }))) act(async () => engine?.removeDevice(device.device));
    };
    const li = h(
      'li',
      { class: `crypt-device ${waits ? 'other' : device.state}` },
      icon(waits ? 'key' : device.state === 'pending' ? 'clock' : device.state === 'foreign' ? 'alert' : 'key'),
      h('span', { class: 'crypt-device-name' }, h('strong', {}, device.name), h('span', { class: 'muted small' }, t(`crypt.device.${waits ? 'other' : device.state}`))),
      !waits && (device.state === 'approved' || own) ? h('button', { type: 'button', class: 'small-button', onclick: rename }, t('crypt.rename')) : null,
      own || waits ? null : h('button', { type: 'button', class: 'small-button danger', onclick: remove }, t('crypt.remove')),
    );
    if (device.state === 'pending' && engine?.status === 'ready') {
      const id = `crypt-code-${device.device}`;
      const code = h('input', { id, autocomplete: 'off', autocapitalize: 'characters', spellcheck: 'false', required: true, placeholder: 'XXXX XXXX XXXX XXXX XXXX XXXX' });
      const approve = (e: Event) => {
        e.preventDefault();
        act(async () => {
          if (await engine.approve(device.device, code.value)) chat.toast(t('crypt.approved'));
          else throw new Error(t('crypt.wrongCode'));
        });
      };
      li.append(h('form', { class: 'crypt-approve', onsubmit: approve }, h('label', { for: id }, t('crypt.codeOf')), h('div', { class: 'row' }, code, h('button', { type: 'submit', class: 'primary' }, t('crypt.approve')))));
    }
    return li;
  };

  let run = 0;
  scope.effect(() => {
    void encryption.version.value;
    const status = encryption.status.value;
    const mine = ++run;
    state.replaceChildren(h('p', { class: status === 'ready' ? 'muted' : 'hint' }, ...(status === 'ready' ? [] : [icon('alert')]), h('span', {}, status === 'ready' ? t('crypt.readyHelp') : t(`crypt.not.${status}`))));
    const { engine } = encryption;
    if (!engine || (status !== 'ready' && status !== 'pending' && status !== 'removed')) {
      list.replaceChildren();
      return;
    }
    if (status === 'removed') {
      list.replaceChildren();
      state.append(h('button', { type: 'button', class: 'primary', onclick: () => act(() => engine.rejoin()) }, t('crypt.rejoin')));
      return;
    }
    void Promise.all([engine.ownDevices(), engine.code()]).then(([devices, code]) => {
      if (mine !== run || !scope.alive) return;
      if (status === 'pending') {
        state.append(h('p', { class: 'safety-number', 'aria-label': t('crypt.code') }, ...code.split(' ').map((group) => h('span', {}, group))), h('p', { class: 'muted small' }, t('crypt.codeHelp')));
      }
      // (A code half typed is not lost to a change elsewhere.)
      if (list.contains(document.activeElement) && document.activeElement instanceof HTMLInputElement && document.activeElement.value) return;
      list.replaceChildren(...devices.map(deviceRow));
    }).catch(failed(chat));
  });
  return h(
    'section',
    { class: 'settings-section', id: 'crypt-settings' },
    h('h3', { id: 'crypt-heading', tabindex: '-1' }, t('crypt.heading')),
    state,
    list,
    h('div', { class: 'row' }, h('button', { type: 'button', class: 'danger', onclick: restart }, t('crypt.reset'))),
    h('p', { class: 'muted small' }, t('crypt.resetHelp')),
  );
}
