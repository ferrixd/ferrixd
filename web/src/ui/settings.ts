/**
 * The settings dialog: tabs for the profile, appearance, notifications,
 * calls and security (passkeys, connection encryption).
 */

import { signal } from '@bquery/bquery/reactive';

import { formatDate } from '../dates';
import { LOCALES, type Locale, i18n, setLocale, t } from '../i18n';
import { install, installWay } from '../install';
import { type PasskeyInfo, cancelled, defaultPasskeyName, listPasskeys, passkeySupported, registerPasskey, removePasskey, renamePasskey } from '../passkey';
import { isHere, minPasswordLength, whoisSessions } from '../account';
import { showPreviews } from '../preview';
import { type Chat, sendTyping } from '../state';
import type { UploadTarget } from '../upload';
import type { CallManager } from '../calls/manager';
import { disablePush, enablePush, pushRevokePending, pushSupported, pushWanted, serverVapidKey } from '../webpush';
import { externalMedia } from '../trust';
import { canChooseOutput } from '../calls/media';
import { type AccountEvents, accountSettings } from './account-settings';
import { privacyField } from './call';
import { deviceSelects } from './call-preview';
import { Scope, h, icon } from './dom';
import { encryptionSettings } from './encryption';
import { type Option, optionList } from './listbox';
import { validNick } from './login';
import { profileEditor } from './profile';
import type { AccountOffer } from './app';

export type Theme = 'system' | 'light' | 'dark';
export type Density = 'comfortable' | 'compact';

export interface SettingsOptions {
  chat: Chat;
  calls: CallManager;
  uploadTarget: () => UploadTarget | null;
  theme: { value: Theme; peek(): Theme };
  applyTheme: (theme: Theme) => void;
  density: { value: Density; peek(): Density };
  showEvents: { value: boolean; peek(): boolean };
  markdown: { value: boolean; peek(): boolean };
  logout: () => void;
  /** Show the keyboard shortcuts. */
  shortcuts?: () => void;
  accountOffer?: AccountOffer;
  accountEvents?: AccountEvents;
  /** Show the app again in the current language (after a switch). */
  relocalize?: () => void;
}

export type SettingsTab = 'profile' | 'appearance' | 'notifications' | 'calls' | 'security';
const TABS: { id: SettingsTab; icon: string }[] = [
  { id: 'profile', icon: 'user' },
  { id: 'appearance', icon: 'palette' },
  { id: 'notifications', icon: 'bell' },
  { id: 'calls', icon: 'phone' },
  { id: 'security', icon: 'shield' },
];

/** What the settings search finds: a control, the tab it is on and the
 * strings that name it. */
const INDEX: { tab: SettingsTab; id: string; text: string; also?: string[] }[] = [
  { tab: 'profile', id: 'set-nick', text: 'settings.nick' },
  { tab: 'profile', id: 'set-away', text: 'settings.away', also: ['settings.setAway'] },
  ...(['display-name', 'pronouns', 'status', 'bio', 'homepage', 'location', 'timezone', 'avatar', 'color'] as const).map((key) => ({ tab: 'profile' as const, id: `profile-${key}`, text: `profile.keys.${key}` })),
  { tab: 'appearance', id: 'theme-system', text: 'settings.theme', also: ['settings.themeDark', 'settings.themeLight'] },
  { tab: 'appearance', id: 'density-comfortable', text: 'settings.density', also: ['settings.compact'] },
  { tab: 'appearance', id: 'set-lang', text: 'settings.language' },
  { tab: 'appearance', id: 'set-events', text: 'settings.showEvents' },
  { tab: 'appearance', id: 'set-markdown', text: 'settings.markdown' },
  { tab: 'appearance', id: 'set-typing', text: 'settings.sendTyping', also: ['settings.privacy'] },
  { tab: 'appearance', id: 'set-link-previews', text: 'settings.linkPreviews' },
  { tab: 'appearance', id: 'set-external-media', text: 'settings.externalMedia', also: ['settings.externalMediaHelp'] },
  { tab: 'appearance', id: 'install-heading', text: 'install.heading' },
  { tab: 'notifications', id: 'settings-panel', text: 'settings.notifications' },
  { tab: 'notifications', id: 'set-push', text: 'settings.push', also: ['settings.pushHelp'] },
  { tab: 'calls', id: 'set-call-privacy', text: 'call.privacy' },
  { tab: 'calls', id: 'set-audio', text: 'call.microphone', also: ['call.devices'] },
  { tab: 'calls', id: 'set-video', text: 'call.camera', also: ['call.devices'] },
  { tab: 'security', id: 'settings-panel', text: 'security.connection', also: ['security.tls'] },
  { tab: 'security', id: 'crypt-heading', text: 'crypt.heading', also: ['crypt.devices', 'crypt.safetyNumber'] },
  { tab: 'security', id: 'account-heading', text: 'account.heading', also: ['account.changePassword', 'account.changeEmail', 'account.devices', 'account.delete', 'login.password'] },
  { tab: 'security', id: 'set-ignore', text: 'ignore.heading', also: ['ignore.add'] },
  { tab: 'security', id: 'passkey-label', text: 'passkey.heading', also: ['passkey.add'] },
];

/** A field that finds a setting by its name and goes to it. */
function settingsSearch(go: (tab: SettingsTab, id: string) => void): HTMLElement {
  const input = h('input', { type: 'search', id: 'settings-search', placeholder: t('settings.search'), 'aria-label': t('settings.search'), autocomplete: 'off', spellcheck: 'false' });
  const { list, show } = optionList(input, 'settings-found', t('settings.search'));
  const none = h('p', { class: 'muted small', role: 'status' });
  list.hidden = true;
  const close = () => {
    input.value = '';
    none.textContent = '';
    list.hidden = true;
    show([]);
  };
  input.addEventListener('input', () => {
    const words = input.value.toLocaleLowerCase().split(/\s+/).filter(Boolean);
    const found = words.length ? INDEX.filter((entry) => {
      const hay = [entry.text, ...(entry.also ?? []), `settings.tabs.${entry.tab}`].map((key) => t(key)).join(' ').toLocaleLowerCase();
      return words.every((word) => hay.includes(word));
    }) : [];
    show(found.map((entry): Option => ({
      id: entry.id,
      content: [h('span', { class: 'option-name' }, t(entry.text)), h('span', { class: 'muted small' }, t(`settings.tabs.${entry.tab}`))],
      pick: () => {
        close();
        go(entry.tab, entry.id);
      },
    })));
    list.hidden = !found.length;
    none.textContent = words.length && !found.length ? t('settings.searchNone') : '';
  });
  input.addEventListener('keydown', (e) => {
    // The first Escape clears the search, the next one closes the dialog.
    if (e.key !== 'Escape' || !input.value) return;
    e.preventDefault();
    e.stopPropagation();
    close();
  });
  return h('div', { class: 'settings-search' }, input, list, none);
}

export function settingsView(scope: Scope, options: SettingsOptions, close: () => void, initial: SettingsTab = 'profile'): HTMLElement {
  const tab = signal<SettingsTab>(initial);
  const panel = h('div', { class: 'settings-panel', role: 'tabpanel', id: 'settings-panel', tabindex: '0' });
  let panelScope: Scope | null = null;
  scope.onCleanup(() => panelScope?.dispose());

  const tabButtons = TABS.map(({ id, icon: ic }) => {
    const b = h('button', { type: 'button', role: 'tab', id: `settings-tab-${id}`, 'aria-controls': 'settings-panel', onclick: () => (tab.value = id) }, icon(ic), h('span', {}, t(`settings.tabs.${id}`)));
    scope.attr(b, 'aria-selected', () => String(tab.value === id));
    scope.attr(b, 'tabindex', () => (tab.value === id ? '0' : '-1'));
    return b;
  });
  const tabList = h('div', { class: 'settings-tabs', role: 'tablist', 'aria-orientation': 'vertical' }, ...tabButtons);
  tabList.addEventListener('keydown', (e) => {
    const idx = TABS.findIndex((x) => x.id === tab.peek());
    const step = e.key === 'ArrowDown' || e.key === 'ArrowRight' ? 1 : e.key === 'ArrowUp' || e.key === 'ArrowLeft' ? -1 : 0;
    if (!step) return;
    e.preventDefault();
    const next = TABS[(idx + step + TABS.length) % TABS.length];
    if (next) {
      tab.value = next.id;
      tabButtons[TABS.indexOf(next)]?.focus();
    }
  });

  scope.effect(() => {
    const current = tab.value;
    // (Its contents are about the account: registered or gone meanwhile.)
    if (current === 'security') void options.chat.client.account.value;
    panelScope?.dispose();
    panelScope = new Scope();
    panel.setAttribute('aria-labelledby', `settings-tab-${current}`);
    panel.replaceChildren(section(panelScope, options, current));
  });

  const go = (to: SettingsTab, id: string) => {
    tab.value = to;
    const target = document.getElementById(id) ?? panel;
    target.scrollIntoView({ block: 'center' });
    // (A radio button group is entered at the chosen one.)
    const chosen = target instanceof HTMLInputElement && target.type === 'radio' ? panel.querySelector<HTMLElement>(`input[name="${target.name}"]:checked`) : null;
    (chosen ?? target).focus();
  };

  return h(
    'div',
    { class: 'settings-shell' },
    h(
      'header',
      { class: 'settings-header' },
      h('h2', { id: 'settings-title' }, t('settings.heading')),
      h('button', { type: 'button', class: 'icon-button', 'aria-label': t('nav.close'), title: t('nav.close'), onclick: close }, icon('close')),
    ),
    h('div', { class: 'settings-body' }, h('div', { class: 'settings-nav' }, settingsSearch(go), tabList, options.shortcuts ? h('button', { type: 'button', class: 'ghost shortcuts-button', onclick: () => { close(); options.shortcuts?.(); } }, icon('keyboard'), h('span', {}, t('shortcuts.heading'))) : null, logoutButton(scope, options, close)), panel),
  );
}

/** "Log out" with an account; without one there is nothing to log out of, so it
 * disconnects (and says so). */
function logoutButton(scope: Scope, options: SettingsOptions, close: () => void): HTMLElement {
  const client = options.chat.client;
  const label = h('span', {});
  const button = h('button', { type: 'button', class: 'danger ghost logout', onclick: () => { close(); options.logout(); } }, icon('logout'), label);
  scope.text(label, () => (client.account.value ? t('nav.logout') : t('nav.disconnect')));
  return button;
}

function section(scope: Scope, options: SettingsOptions, tab: SettingsTab): HTMLElement {
  switch (tab) {
    case 'profile':
      return h('div', {}, accountSection(scope, options), accountOfferSection(scope, options), profileEditor(scope, options.chat, options.uploadTarget));
    case 'appearance':
      return appearanceSection(scope, options);
    case 'notifications':
      return notificationsSection(options);
    case 'calls':
      return callsSection(scope, options.calls);
    case 'security':
      return h('div', {}, connectionSection(scope, options), encryptionSettings(scope, options.chat), options.chat.client.account.peek() && options.accountEvents ? accountSettings(scope, options.chat, options.accountEvents) : null, passkeySection(scope, options), ignoreSection(scope, options.chat));
  }
}

function callsSection(scope: Scope, calls: CallManager): HTMLElement {
  const privacy = privacyField(calls);
  const section = h('section', { class: 'settings-section' }, h('h3', {}, t('settings.tabs.calls')), privacy ?? h('p', { class: 'muted' }, t('settings.noCalls')));
  if (privacy) {
    section.append(h('h3', {}, t('call.devices')), ...deviceSelects(scope, calls, (kind, id) => calls.useDevice(kind, id), 'set').fields);
    if (!canChooseOutput()) section.append(h('p', { class: 'muted small' }, t('call.outputBySystem')));
  }
  return section;
}

function accountSection(scope: Scope, options: SettingsOptions): HTMLElement {
  const client = options.chat.client;
  const nick = h('input', { id: 'set-nick', value: client.nick.peek(), autocapitalize: 'off', spellcheck: 'false', autocomplete: 'nickname', required: true, maxlength: client.maxNickLength() });
  const away = h('input', { id: 'set-away', placeholder: t('settings.awayPlaceholder'), maxlength: 200 });
  const who = h('p', { class: 'muted' });
  scope.text(who, () => (client.account.value ? t('settings.loggedInAs', { account: client.account.value }) : t('settings.notLoggedIn')));
  // The nick field follows renames (a forced one, a change elsewhere)
  // unless it is being edited.
  scope.effect(() => {
    const current = client.nick.value;
    if (document.activeElement !== nick) nick.value = current;
  });
  const nickStatus = h('p', { class: 'muted small', role: 'status' });
  const awayStatus = h('p', { class: 'muted small', role: 'status' });
  // The server's answers: 305/306 for away, a NICK echo or an error for
  // the nick (errors also show as toasts).
  // Renames sent and not yet answered, oldest first (the same nick may be
  // asked for twice), and the nick the next echo comes from.
  const pendingNicks: string[] = [];
  let pendingFrom = '';
  // A rename answered (echoed or refused) answers those sent before it,
  // which the server handled first.
  const answer = (nick: string | undefined): boolean => {
    const at = nick === undefined ? 0 : pendingNicks.indexOf(nick);
    if (at >= 0) pendingNicks.splice(0, at + 1);
    return at >= 0;
  };
  const off = client.onMessage((msg) => {
    if (msg.command === '306') awayStatus.textContent = t('settings.awayOn');
    else if (msg.command === '305') awayStatus.textContent = t('settings.awayOff');
    // Our own rename: from the nick we had, not someone else taking it.
    // Exact: `bob` then `Bob` are two renames. Only the latest is reported.
    else if (pendingNicks.length && msg.command === 'NICK' && msg.source && client.fold(msg.source.name) === client.fold(pendingFrom)) {
      const to = msg.params[0] ?? '';
      pendingFrom = to;
      if (answer(to) && !pendingNicks.length) nickStatus.textContent = t('settings.nickChanged', { nick: to });
    } else if (pendingNicks.length && /^4(3[1-7]|84)$/.test(msg.command)) {
      nickStatus.textContent = msg.params.at(-1) ?? '';
      answer(msg.params.length > 2 ? msg.params[1] : undefined);
    }
  });
  scope.onCleanup(off);
  // A connection that ends answers none of its renames: the next one starts afresh.
  scope.onCleanup(client.onClose(() => (pendingNicks.length = 0)));
  const nickForm = h(
    'form',
    {
      class: 'row',
      onsubmit: (e: Event) => {
        e.preventDefault();
        const value = nick.value.trim();
        // Exact: a change of case only is a rename too.
        if (!value || value === client.nick.peek()) return;
        if (!validNick(value, client.maxNickLength())) {
          nickStatus.textContent = t('login.nickHint');
          return;
        }
        const from = client.nick.peek();
        if (!client.send('NICK', [value])) {
          nickStatus.textContent = t('upgrade.offline');
          return;
        }
        if (!pendingNicks.length) pendingFrom = from;
        pendingNicks.push(value);
        nickStatus.textContent = '';
      },
    },
    nick,
    h('button', { type: 'submit' }, t('settings.changeNick')),
  );
  const awayForm = h(
    'form',
    {
      class: 'row',
      onsubmit: (e: Event) => {
        e.preventDefault();
        if (away.value.trim()) client.send('AWAY', [away.value.trim()]);
      },
    },
    away,
    h('button', { type: 'submit' }, t('settings.setAway')),
    h('button', { type: 'button', class: 'ghost', onclick: () => { away.value = ''; client.send('AWAY', []); } }, t('settings.back')),
  );
  return h(
    'section',
    { class: 'settings-section' },
    h('h3', {}, t('settings.identity')),
    who,
    h('div', { class: 'field' }, h('label', { for: 'set-nick' }, t('settings.nick')), nickForm, nickStatus),
    h('div', { class: 'field' }, h('label', { for: 'set-away' }, t('settings.away')), awayForm, awayStatus),
  );
}

/** The way to an account without one: register the nick in place (when the
 * server takes registrations) or log in with an existing account. */
function accountOfferSection(scope: Scope, options: SettingsOptions): HTMLElement | null {
  const offer = options.accountOffer;
  const client = options.chat.client;
  if (!offer) return null;
  const section = h('section', { class: 'settings-section upgrade', 'aria-labelledby': 'upgrade-heading' });
  scope.effect(() => {
    section.hidden = Boolean(client.account.value);
  });
  section.append(h('h3', { id: 'upgrade-heading' }, icon('userPlus'), t('upgrade.heading')));
  const intro = h('p', { class: 'muted' });
  scope.text(intro, () => t(offer.register ? 'upgrade.intro' : 'upgrade.introLogin', { nick: client.nick.value }));
  section.append(intro);
  const capability = client.available.get('draft/account-registration');
  if (offer.register && capability !== undefined) {
    const needsEmail = capability.split(',').includes('email-required');
    const email = h('input', { id: 'upgrade-email', type: 'email', autocomplete: 'email', required: needsEmail });
    const password = h('input', { id: 'upgrade-password', type: 'password', autocomplete: 'new-password', required: true, minlength: minPasswordLength(client) });
    const confirmPassword = h('input', { id: 'upgrade-confirm', type: 'password', autocomplete: 'new-password', required: true });
    const remember = h('input', { id: 'upgrade-remember', type: 'checkbox', checked: true });
    const error = h('p', { class: 'field-error', role: 'alert', hidden: true });
    const submit = h('button', { type: 'submit', class: 'primary' });
    scope.text(submit, () => t('upgrade.register', { nick: client.nick.value }));
    const checkMatch = () => confirmPassword.setCustomValidity(confirmPassword.value && confirmPassword.value !== password.value ? t('upgrade.mismatch') : '');
    password.addEventListener('input', checkMatch);
    confirmPassword.addEventListener('input', checkMatch);
    let alive = true;
    scope.onCleanup(() => (alive = false));
    const form = h(
      'form',
      {
        class: 'upgrade-form',
        onsubmit: async (e: Event) => {
          e.preventDefault();
          checkMatch();
          if (!form.reportValidity()) return;
          submit.disabled = true;
          error.hidden = true;
          const reason = await offer.register?.(email.value.trim(), password.value, remember.checked);
          if (!alive) return;
          submit.disabled = false;
          if (reason) {
            error.textContent = reason;
            error.hidden = false;
          } else {
            password.value = '';
            confirmPassword.value = '';
          }
        },
      },
      h('div', { class: 'field' }, h('label', { for: 'upgrade-email' }, needsEmail ? t('upgrade.email') : t('login.email')), email),
      h('div', { class: 'field' }, h('label', { for: 'upgrade-password' }, t('login.password')), password),
      h('div', { class: 'field' }, h('label', { for: 'upgrade-confirm' }, t('upgrade.confirm')), confirmPassword),
      h('div', { class: 'field inline' }, remember, h('label', { for: 'upgrade-remember' }, t('login.remember'))),
      error,
      submit,
    );
    section.append(form);
  }
  section.append(
    h('p', { class: 'upgrade-login' }, h('span', { class: 'muted' }, t('upgrade.haveAccount')), ' ', h('button', { type: 'button', class: 'link', onclick: () => offer.login() }, t('upgrade.login'))),
  );
  return section;
}

function choice<T extends string>(name: string, value: T, items: readonly (readonly [T, string, string?])[], change: (v: T) => void): HTMLElement {
  const group = h('div', { class: 'segmented', role: 'radiogroup', 'aria-label': name });
  for (const [v, label, ic] of items) {
    const id = `${name}-${v}`;
    const input = h('input', { type: 'radio', name, id, value: v, checked: v === value });
    input.addEventListener('change', () => input.checked && change(v));
    group.append(input, h('label', { for: id }, ic ? icon(ic) : null, label));
  }
  return group;
}

/** Installing the client as an app: a button where the browser offers it,
 * the way through its menu elsewhere. */
function installField(scope: Scope): HTMLElement {
  const text = h('p', { class: 'muted', role: 'status' });
  const button = h('button', { type: 'button', id: 'set-install', onclick: () => void install() }, icon('download'), t('install.action'));
  scope.effect(() => {
    const way = installWay();
    button.hidden = way !== 'prompt';
    text.textContent = t(`install.${way}`);
  });
  return h('div', { class: 'field' }, h('h3', { id: 'install-heading', tabindex: '-1' }, t('install.heading')), text, button);
}

function appearanceSection(scope: Scope, options: SettingsOptions): HTMLElement {
  const langSelect = h('select', { id: 'set-lang' });
  for (const [value, label] of Object.entries(LOCALES)) {
    langSelect.append(h('option', { value, selected: i18n.$locale.peek() === value }, label));
  }
  langSelect.addEventListener('change', () => {
    setLocale(langSelect.value as Locale);
    document.documentElement.lang = langSelect.value;
    // Rebuild the views in the new language; the connection stays (a
    // reload would end a session without an account).
    options.relocalize?.();
  });
  const events = h('input', { id: 'set-events', type: 'checkbox', role: 'switch', checked: options.showEvents.peek() });
  events.addEventListener('change', () => (options.showEvents.value = events.checked));
  const markdown = h('input', { id: 'set-markdown', type: 'checkbox', role: 'switch', checked: options.markdown.peek(), 'aria-describedby': 'set-markdown-help' });
  markdown.addEventListener('change', () => (options.markdown.value = markdown.checked));
  const typing = h('input', { id: 'set-typing', type: 'checkbox', role: 'switch', checked: sendTyping.peek(), 'aria-describedby': 'set-typing-help' });
  typing.addEventListener('change', () => (sendTyping.value = typing.checked));
  const previews = h('input', { id: 'set-link-previews', type: 'checkbox', role: 'switch', checked: showPreviews.peek(), 'aria-describedby': 'set-link-previews-help' });
  previews.addEventListener('change', () => (showPreviews.value = previews.checked));
  const external = h('input', { id: 'set-external-media', type: 'checkbox', role: 'switch', checked: externalMedia.peek(), 'aria-describedby': 'set-external-media-help' });
  external.addEventListener('change', () => (externalMedia.value = external.checked));
  return h(
    'section',
    { class: 'settings-section' },
    h('h3', {}, t('settings.look')),
    h(
      'div',
      { class: 'field' },
      h('span', { class: 'label' }, t('settings.theme')),
      choice('theme', options.theme.peek(), [['system', t('settings.themeSystem'), 'monitor'], ['light', t('settings.themeLight')], ['dark', t('settings.themeDark')]] as const, (v) => {
        options.theme.value = v;
        options.applyTheme(v);
      }),
    ),
    h(
      'div',
      { class: 'field' },
      h('span', { class: 'label' }, t('settings.density')),
      choice('density', options.density.peek(), [['comfortable', t('settings.comfortable')], ['compact', t('settings.compact')]] as const, (v) => {
        options.density.value = v;
        document.documentElement.dataset.density = v;
      }),
    ),
    h('div', { class: 'field' }, h('label', { for: 'set-lang' }, t('settings.language')), langSelect),
    h('h3', {}, t('settings.messages')),
    h('div', { class: 'field switch' }, events, h('label', { for: 'set-events' }, t('settings.showEvents'))),
    h('div', { class: 'field switch' }, markdown, h('label', { for: 'set-markdown' }, t('settings.markdown'))),
    h('p', { class: 'muted small', id: 'set-markdown-help' }, t('settings.markdownHelp')),
    h('div', { class: 'field switch' }, typing, h('label', { for: 'set-typing' }, t('settings.sendTyping'))),
    h('p', { class: 'muted small', id: 'set-typing-help' }, t('settings.sendTypingHelp')),
    h('div', { class: 'field switch' }, previews, h('label', { for: 'set-link-previews' }, t('settings.linkPreviews'))),
    h('p', { class: 'muted small', id: 'set-link-previews-help' }, t('settings.linkPreviewsHelp')),
    h('div', { class: 'field switch' }, external, h('label', { for: 'set-external-media' }, t('settings.externalMedia'))),
    h('p', { class: 'muted small', id: 'set-external-media-help' }, t('settings.externalMediaHelp')),
    installField(scope),
  );
}

function notificationsSection(options: SettingsOptions): HTMLElement {
  const client = options.chat.client;
  const state = h('p', { class: 'muted' });
  const button = h('button', { type: 'button', class: 'primary' }, icon('bell'), t('settings.enable'));
  const refresh = () => {
    const supported = 'Notification' in window;
    const permission = supported ? Notification.permission : 'denied';
    button.hidden = !supported || permission !== 'default';
    state.textContent = !supported ? (installWay() === 'ios' ? t('install.iosNotify') : t('settings.notifyUnsupported')) : permission === 'granted' ? t('settings.notifyOn') : permission === 'denied' ? t('settings.notifyBlocked') : t('settings.notifyOff');
  };
  button.addEventListener('click', async () => {
    if ('Notification' in window) await Notification.requestPermission();
    refresh();
  });
  refresh();
  const section = h('section', { class: 'settings-section' }, h('h3', {}, t('settings.notifications')), h('p', {}, t('settings.notifyHelp')), state, button);

  // Web Push: notifications while the tab is closed, if the server offers it.
  if (pushSupported() && serverVapidKey(client) && client.account.peek()) {
    // A turn-off that could not finish stays switched on (with its error),
    // so switching off again retries it.
    const pending = pushRevokePending();
    const toggle = h('input', { id: 'set-push', type: 'checkbox', role: 'switch', checked: pushWanted(client.account.peek()) || pending }) as HTMLInputElement;
    const status = h('p', { class: 'muted', role: 'status' }, pending ? t('settings.pushOffFailed') : '');
    toggle.addEventListener('change', async () => {
      toggle.disabled = true;
      if (toggle.checked) {
        const ok = await enablePush(client);
        toggle.checked = ok;
        status.textContent = ok ? t('settings.pushOn') : Notification.permission === 'denied' ? t('settings.notifyBlocked') : t('settings.pushFailed');
      } else {
        // Off only once the server confirmed it, too.
        const off = await disablePush(client).catch(() => false);
        // Unconfirmed: stays switched on, so switching off again retries.
        toggle.checked = !off;
        status.textContent = off ? t('settings.pushOff') : t('settings.pushOffFailed');
      }
      toggle.disabled = false;
      refresh();
    });
    section.append(
      h('div', { class: 'field switch' }, toggle, h('label', { for: 'set-push' }, t('settings.push'))),
      h('p', { class: 'muted' }, t('settings.pushHelp')),
      status,
    );
  } else if (pushSupported() && serverVapidKey(client) && !client.account.peek()) {
    section.append(h('p', { class: 'hint' }, icon('alert'), t('settings.pushNeedsAccount')));
  }
  return section;
}

/** How this connection is encrypted, from the server's WHOIS 671 line. */
function connectionSection(scope: Scope, options: SettingsOptions): HTMLElement {
  const client = options.chat.client;
  // The answer takes a moment. Its room is kept free (by a text as long as the
  // longest one to expect), or everything below would jump when it arrives,
  // away from under a click.
  const [title, detail] = location.protocol === 'https:' ? [t('security.pq'), t('security.pqDetail', { group: 'X25519MLKEM768' })] : [t('security.plain'), t('security.plainDetail')];
  const status = h(
    'div',
    { class: 'security-status waiting', role: 'status' },
    h('span', { class: 'spinner', 'aria-hidden': 'true' }),
    h('div', { 'aria-hidden': 'true' }, h('strong', {}, title), h('p', {}, detail)),
  );
  let alive = true;
  scope.onCleanup(() => (alive = false));
  void client.request('WHOIS', [client.nick.peek()]).then((reply) => {
    if (!alive) return;
    // (Without such a list, one line for the whole user. With one, but this
    // connection not in it, what another one has says nothing about this.)
    const sessions = whoisSessions(reply);
    const mine = sessions.length ? (sessions.find(isHere) ?? []) : reply;
    const secure = mine.find((m) => m.command === '671');
    const text = secure?.params.at(-1) ?? '';
    const group = /post-quantum key exchange (\S+)/.exec(text)?.[1];
    const tls = location.protocol === 'https:';
    let tone: 'pq' | 'tls' | 'none';
    let title: string;
    let detail: string;
    if (group) {
      tone = 'pq';
      title = t('security.pq');
      detail = t('security.pqDetail', { group });
    } else if (secure || tls) {
      tone = 'tls';
      title = t('security.tls');
      detail = t('security.tlsDetail');
    } else {
      tone = 'none';
      title = t('security.plain');
      detail = t('security.plainDetail');
    }
    status.style.minHeight = `${status.offsetHeight}px`;
    status.className = `security-status ${tone}`;
    status.replaceChildren(icon(tone === 'none' ? 'unlock' : 'shield'), h('div', {}, h('strong', {}, title), h('p', {}, detail)));
  });
  return h('section', { class: 'settings-section' }, h('h3', {}, t('security.connection')), status);
}

/** Whose messages are hidden: to be added and removed. */
function ignoreSection(scope: Scope, chat: Chat): HTMLElement {
  const list = h('ul', { class: 'ignore-list', 'aria-labelledby': 'ignore-heading' });
  const none = h('p', { class: 'muted' }, t('ignore.none'));
  scope.effect(() => {
    const people = chat.ignored.people.value;
    none.hidden = people.length > 0;
    list.replaceChildren(
      ...people.map((p) => {
        const label = t('ignore.removeOf', { nick: p.nick });
        return h('li', {}, h('span', {}, p.nick, p.account && p.account !== p.nick ? h('span', { class: 'muted small' }, ` (${p.account})`) : null), h('button', { type: 'button', class: 'icon-button', title: label, 'aria-label': label, onclick: () => chat.ignore(p.nick, p.account, false) }, icon('close')));
      }),
    );
  });
  const nick = h('input', { id: 'set-ignore', autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false', required: true, pattern: '[^\\s!@*,]+' });
  const form = h(
    'form',
    {
      class: 'row',
      onsubmit: (e: Event) => {
        e.preventDefault();
        chat.ignore(nick.value.trim(), undefined, true);
        nick.value = '';
      },
    },
    nick,
    h('button', { type: 'submit' }, icon('plus'), t('ignore.add')),
  );
  return h(
    'section',
    { class: 'settings-section' },
    h('h3', { id: 'ignore-heading' }, t('ignore.heading')),
    h('p', { class: 'muted' }, t('ignore.help')),
    none,
    list,
    h('div', { class: 'field' }, h('label', { for: 'set-ignore' }, t('ignore.nick')), form),
  );
}

function passkeySection(scope: Scope, options: SettingsOptions): HTMLElement {
  const client = options.chat.client;
  const section = h('section', { class: 'settings-section', 'aria-labelledby': 'passkeys-heading' });
  section.append(h('h3', { id: 'passkeys-heading' }, icon('key'), t('passkey.heading')), h('p', { class: 'muted' }, t('passkey.intro')));
  if (!client.account.peek()) {
    section.append(h('p', { class: 'hint' }, t('passkey.needAccount')));
    return section;
  }
  if (!passkeySupported()) {
    section.append(h('p', { class: 'hint' }, t('passkey.unsupported')));
    return section;
  }
  if (!(client.available.get('sasl') ?? '').split(',').includes('WEBAUTHN')) {
    section.append(h('p', { class: 'hint' }, t('passkey.serverOff')));
    return section;
  }

  const list = h('ul', { class: 'passkey-list', 'aria-live': 'polite' });
  const keys = signal<PasskeyInfo[] | null>(null);
  const busy = signal(false);
  let alive = true;
  scope.onCleanup(() => (alive = false));
  const load = async () => {
    try {
      const { passkeys } = await listPasskeys(client);
      if (alive) keys.value = passkeys;
    } catch (err) {
      if (alive) {
        keys.value = [];
        options.chat.toast(String((err as Error).message ?? err), 'error');
      }
    }
  };
  void load();

  const date = (ms: number) => (ms ? formatDate(ms) : t('passkey.never'));
  scope.effect(() => {
    const items = keys.value;
    if (items === null) {
      list.replaceChildren(h('li', { class: 'muted' }, h('span', { class: 'spinner', 'aria-hidden': 'true' })));
      return;
    }
    if (items.length === 0) {
      list.replaceChildren(h('li', { class: 'empty' }, t('passkey.none')));
      return;
    }
    list.replaceChildren(
      ...items.map((key) => {
        const name = key.name || t('passkey.unnamed');
        const rename = h('button', {
          type: 'button',
          class: 'icon-button',
          title: t('passkey.rename'),
          'aria-label': `${t('passkey.rename')}: ${name}`,
          onclick: async () => {
            const label = prompt(t('passkey.renamePrompt'), key.name)?.trim();
            if (!label || label === key.name) return;
            try {
              await renamePasskey(client, key.id, label);
              await load();
            } catch (err) {
              options.chat.toast(String((err as Error).message ?? err), 'error');
            }
          },
        }, icon('edit'));
        const remove = h('button', {
          type: 'button',
          class: 'icon-button danger',
          title: t('passkey.remove'),
          'aria-label': `${t('passkey.remove')}: ${name}`,
          onclick: async () => {
            if (!confirm(t('passkey.removeConfirm', { name }))) return;
            try {
              await removePasskey(client, key.id);
              await load();
              options.chat.toast(t('passkey.removed'));
            } catch (err) {
              options.chat.toast(String((err as Error).message ?? err), 'error');
            }
          },
        }, icon('trash'));
        return h(
          'li',
          { class: 'passkey' },
          h('span', { class: 'passkey-icon' }, icon('key')),
          h(
            'div',
            { class: 'passkey-main' },
            h('strong', {}, name),
            h(
              'span',
              { class: 'muted small' },
              t('passkey.meta', { created: date(key.created), used: date(key.lastUsed) }),
              ' · ',
              key.synced ? t('passkey.synced') : t('passkey.device'),
              ' · ',
              key.alg,
            ),
          ),
          rename,
          remove,
        );
      }),
    );
  });

  const label = h('input', { id: 'passkey-label', value: defaultPasskeyName(), maxlength: 64, autocomplete: 'off' });
  const add = h('button', { type: 'button', class: 'primary' }, icon('plus'), t('passkey.add'));
  scope.effect(() => {
    add.disabled = busy.value;
  });
  add.addEventListener('click', async () => {
    busy.value = true;
    try {
      await registerPasskey(client, label.value.trim(), (keys.peek() ?? []).map((k) => k.id));
      options.chat.toast(t('passkey.added'));
      await load();
    } catch (err) {
      if (!cancelled(err)) options.chat.toast(String((err as Error).message ?? err), 'error');
    } finally {
      busy.value = false;
    }
  });
  section.append(list, h('div', { class: 'field' }, h('label', { for: 'passkey-label' }, t('passkey.label')), h('div', { class: 'row' }, label, add)));
  return section;
}
