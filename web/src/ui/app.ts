/**
 * The chat shell: buffer sidebar, header, message pane, member list,
 * settings dialog and toasts. Mobile-first: below 900px the sidebar and
 * member list become drawers (buttons, edge swipes, Escape to close).
 */

import type { UploadTarget } from '../upload';
import { trapFocus, releaseFocus } from '@bquery/bquery/a11y';
import { mediaQuery } from '@bquery/bquery/media';
import { computed, persistedSignal, signal } from '@bquery/bquery/reactive';

import type { CallManager } from '../calls/manager';
import { t } from '../i18n';
import type { Buffer, Chat } from '../state';
import { callButtons, callPanel, ringingView } from './call';
import { Scope, h, icon } from './dom';
import type { AccountEvents } from './account-settings';
import { openBots } from './channel-bots';
import { askForKey, openChannelSettings } from './channel-settings';
import { openChannels } from './channels';
import { lockButton } from './encryption';
import { memberList } from './members';
import { messagePane } from './messages';
import { openSearch } from './search';
import { commandKey, openShortcuts } from './shortcuts';
import { openSwitcher } from './switcher';
import { avatar, openProfileCard } from './profile';
import { type Density, type SettingsTab, type Theme, settingsView } from './settings';

export type { Theme } from './settings';

export interface AppOptions {
  chat: Chat;
  calls: CallManager;
  network: string;
  canUpload: () => boolean;
  uploadTarget: () => UploadTarget | null;
  logout: () => void;
  /** Ways to an account for a session without one (see `AccountOffer`). */
  accountOffer?: AccountOffer;
  /** What follows a change to the account in the settings. */
  accountEvents?: AccountEvents;
  /** Show a conversation (a notification was clicked). */
  open?: (target: string) => void;
  /** Build the app again (in a newly chosen language). */
  relocalize?: () => void;
  /** Open the settings on this tab once shown. */
  settingsTab?: SettingsTab;
}

/** How a session without an account gets one without being lost. */
export interface AccountOffer {
  /** Back to the login screen, on the account tab. */
  login: () => void;
  /** Register the current nick as an account (when the server allows it):
   * the server's reason when it refused, or null. */
  register?: (email: string, password: string, remember: boolean) => Promise<string | null>;
  /** An account registered here that still waits for its e-mail code
   * (the verification screen was left for later), and the way back to it. */
  verification?: { account: () => string | null; resume: () => void };
}

export const theme = persistedSignal<Theme>('ferrix.theme', 'system');
export const density = persistedSignal<Density>('ferrix.density', 'comfortable');
const showEvents = persistedSignal('ferrix.showEvents', true);
const markdown = persistedSignal('ferrix.markdown', true);

/** Whether messages are shown with Markdown (for previews outside the app). */
export const markdownEnabled = (): boolean => markdown.peek();

/** The surface of the top bar (`--surface`). */
const THEME_COLOURS = { light: '#ffffff', dark: '#151820' } as const;

export function applyTheme(value: Theme): void {
  if (value === 'system') delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = value;
  document.documentElement.dataset.density = density.peek();
  // The browser's (or the app window's) own bar follows a chosen theme, too.
  for (const meta of document.head.querySelectorAll<HTMLMetaElement>('meta[name="theme-color"]')) {
    const own = meta.media.includes('dark') ? 'dark' : 'light';
    meta.content = THEME_COLOURS[value === 'system' ? own : value];
  }
}

export function appView(scope: Scope, options: AppOptions): HTMLElement {
  const { chat } = options;
  const client = chat.client;
  const narrow = mediaQuery('(max-width: 899px)');
  scope.onCleanup(() => narrow.destroy());
  const sidebarOpen = signal(false);
  const membersOpen = persistedSignal('ferrix.members', true);
  const active = computed(() => chat.buffers.value.find((b) => chat.key(b.name.value) === chat.active.value) ?? chat.server);

  // ----- sidebar ------------------------------------------------------------

  /** Into the conversation: its text field, or on a touch device (where that
   * opens the keyboard) the messages. */
  const focusConversation = () => {
    const input = shell.querySelector<HTMLElement>('.composer textarea');
    if (input && !matchMedia('(pointer: coarse)').matches) input.focus();
    else document.getElementById('messages')?.focus();
  };
  // A channel asked for is there: on to writing in it, unless the user went
  // elsewhere meanwhile.
  let opened = chat.opened.peek();
  scope.effect(() => {
    if (chat.opened.value === opened) return;
    opened = chat.opened.value;
    requestAnimationFrame(() => {
      const at = document.activeElement;
      if (!at || at === document.body || at.id === 'messages' || at.closest('.quick')) focusConversation();
    });
  });
  const switcher = () => openSwitcher(chat, scope, () => {
    sidebarOpen.value = false;
    focusConversation();
  });
  const search = (text = '') => openSearch(chat, active.peek(), scope, text);
  const help = () => openShortcuts(scope);
  const channels = (text = '') => openChannels(chat, scope, () => {
    sidebarOpen.value = false;
    focusConversation();
  }, text);

  const bufferButton = (buffer: Buffer) => {
    const key = () => chat.key(buffer.name.value);
    const badge = h('span', { class: 'badge', 'aria-hidden': 'true' });
    // The badge in words, for screen readers.
    const count = h('span', { class: 'sr-only' });
    const b = h(
      'button',
      {
        type: 'button',
        class: 'buffer',
        onclick: () => {
          chat.select(key());
          sidebarOpen.value = false;
          focusConversation();
        },
      },
      icon(buffer.kind === 'channel' ? 'hash' : buffer.kind === 'query' ? 'at' : 'server'),
      h('span', { class: 'name' }, buffer.kind === 'server' ? t('nav.server') : buffer.name.peek()),
      badge,
      count,
    );
    scope.effect(() => {
      const unread = buffer.unread.value;
      const hl = buffer.highlights.value;
      badge.textContent = unread ? String(unread > 99 ? '99+' : unread) : '';
      badge.hidden = unread === 0;
      const away = buffer.kind === 'channel' && !buffer.joined.value;
      count.textContent = [unread ? t(hl ? 'nav.unreadMentions' : 'nav.unread', { count: unread, mentions: hl }) : '', away ? t('nav.notJoined') : ''].filter(Boolean).map((x) => `, ${x}`).join('');
      b.classList.toggle('unread', unread > 0);
      b.classList.toggle('mention', hl > 0 || (buffer.kind === 'query' && unread > 0));
      b.classList.toggle('parted', buffer.kind === 'channel' && !buffer.joined.value);
      if (chat.active.value === key()) b.setAttribute('aria-current', 'page');
      else b.removeAttribute('aria-current');
    });
    return h('li', {}, b);
  };

  const channelsList = h('ul', { class: 'buffers', 'aria-label': t('nav.channels') });
  // Nothing joined yet (a first visit, say): say how to start.
  const noChannels = h('p', { class: 'sidebar-empty muted small' }, t('nav.noChannels'));
  const queriesList = h('ul', { class: 'buffers', 'aria-label': t('nav.direct') });
  const serverList = h('ul', { class: 'buffers' });
  let rendered: Buffer[] = [];
  scope.effect(() => {
    const buffers = chat.buffers.value;
    if (buffers.length === rendered.length && buffers.every((b, i) => b === rendered[i])) return;
    rendered = buffers;
    serverList.replaceChildren(...buffers.filter((b) => b.kind === 'server').map(bufferButton));
    const channels = buffers.filter((b) => b.kind === 'channel');
    channelsList.replaceChildren(...channels.map(bufferButton));
    noChannels.hidden = channels.length > 0;
    queriesList.replaceChildren(...buffers.filter((b) => b.kind === 'query').map(bufferButton));
  });

  const quickForm = (label: string, placeholder: string, act: (value: string) => void) => {
    const input = h('input', { placeholder, 'aria-label': label, autocapitalize: 'off', spellcheck: 'false' });
    return h(
      'form',
      {
        class: 'quick',
        onsubmit: (e: Event) => {
          e.preventDefault();
          const value = input.value.trim();
          if (value) act(value);
          input.value = '';
          sidebarOpen.value = false;
        },
      },
      input,
      h('button', { type: 'submit', class: 'icon-button', 'aria-label': label, title: label }, icon('plus')),
    );
  };

  const stateBadge = h('span', { class: 'state', role: 'status' });
  scope.effect(() => {
    const state = client.state.value;
    stateBadge.textContent = t(`state.${state}`);
    stateBadge.dataset.state = state;
  });

  const sidebar = h(
    'nav',
    { class: 'sidebar', id: 'sidebar', 'aria-label': t('nav.menu') },
    h('header', {}, h('strong', { class: 'network' }, options.network), stateBadge),
    h('button', { type: 'button', class: 'find', 'aria-keyshortcuts': 'Control+K', onclick: switcher }, icon('search'), h('span', {}, t('switcher.open')), h('kbd', { 'aria-hidden': 'true' }, 'Ctrl+K')),
    serverList,
    h('div', { class: 'nav-head' }, h('h2', {}, t('nav.channels')), h('button', { type: 'button', class: 'icon-button', title: t('channels.open'), 'aria-label': t('channels.open'), onclick: () => channels() }, icon('search'))),
    channelsList,
    noChannels,
    quickForm(t('nav.join'), t('nav.joinPlaceholder'), (v) => chat.join(client.isChannel(v) ? v : `#${v}`)),
    h('h2', {}, t('nav.direct')),
    queriesList,
    quickForm(t('nav.message'), t('nav.messagePlaceholder'), (v) => chat.openQuery(v)),
    accountCard(),
    h(
      'footer',
      { class: 'me-card' },
      (() => {
        const name = h('strong', {});
        const sub = h('span', { class: 'muted small' });
        scope.text(name, () => chat.profiles.displayName(client.nick.value));
        scope.text(sub, () => {
          const p = chat.profiles.get(client.nick.value);
          return p.status || (client.account.value ? `@${client.account.value}` : '');
        });
        return h(
          'button',
          { type: 'button', class: 'me', title: t('profile.edit'), onclick: () => openSettings('profile') },
          avatar(scope, chat, () => client.nick.value, 'sm'),
          h('span', { class: 'me-text' }, name, sub),
        );
      })(),
      h('button', { type: 'button', class: 'icon-button', title: t('nav.settings'), 'aria-label': t('nav.settings'), onclick: () => openSettings() }, icon('gear')),
    ),
  );

  /** Without an account: that the nick is not registered, and the way to keep it. */
  function accountCard(): HTMLElement | null {
    const offer = options.accountOffer;
    if (!offer) return null;
    const card = h(
      'div',
      { class: 'account-card' },
      h('p', {}, h('strong', {}, t('nav.noAccountTitle')), ' ', h('span', { class: 'muted' }, t('nav.noAccountText'))),
      h('button', { type: 'button', class: 'primary small-button', onclick: () => openSettings('profile') }, icon('userPlus'), offer.register ? t('upgrade.cta') : t('upgrade.login')),
    );
    // A registration waiting for its code: the way back to entering it.
    const pending = offer.verification;
    const resume = pending ? h('button', { type: 'button', class: 'small-button verify-resume', onclick: pending.resume }) : null;
    if (resume) card.append(resume);
    scope.effect(() => {
      card.hidden = Boolean(client.account.value) || client.state.value !== 'connected';
      const account = pending?.account() ?? null;
      if (!resume) return;
      resume.hidden = !account;
      resume.textContent = account ? t('upgrade.verifyPending', { account }) : '';
    });
    return card;
  }

  // ----- header -------------------------------------------------------------

  const title = h('h1', { class: 'title' });
  const topic = h('p', { class: 'topic' });
  scope.effect(() => {
    const buf = active.value;
    title.textContent = buf.kind === 'server' ? options.network : buf.name.value;
    topic.textContent = buf.kind === 'channel' ? buf.topic.value : '';
    topic.title = topic.textContent;
  });
  const menuButton = h('button', { type: 'button', class: 'icon-button only-narrow', 'aria-label': t('nav.menu'), 'aria-controls': 'sidebar', onclick: () => (sidebarOpen.value = !sidebarOpen.peek()) }, icon('menu'));
  scope.attr(menuButton, 'aria-expanded', () => String(sidebarOpen.value));
  const membersButton = h('button', { type: 'button', class: 'icon-button', 'aria-label': t('nav.members'), 'aria-controls': 'members', onclick: () => (membersOpen.value = !membersOpen.peek()) }, icon('users'));
  scope.attr(membersButton, 'aria-expanded', () => String(membersOpen.value));
  const leaveButton = h('button', { type: 'button', class: 'icon-button', onclick: () => chat.part(active.peek()) }, icon('close'));
  scope.effect(() => {
    const buf = active.value;
    membersButton.hidden = buf.kind !== 'channel';
    leaveButton.hidden = buf.kind === 'server';
    leaveButton.title = buf.kind === 'channel' ? t('chat.part') : t('chat.closeQuery');
    leaveButton.setAttribute('aria-label', leaveButton.title);
  });
  const manageButton = h('button', { type: 'button', class: 'icon-button', 'aria-label': t('channel.settings'), title: t('channel.settings'), onclick: () => void openChannelSettings(chat, active.peek(), scope) }, icon('sliders'));
  scope.effect(() => {
    manageButton.hidden = !chat.operates(active.value);
  });
  const reconnect = h('button', { type: 'button', class: 'link', onclick: () => client.kick() }, t('state.reconnect'));
  // Why the connection ended, when the client waits for "Reconnect".
  const reason = h('span', { class: 'muted state-error', role: 'status' });
  scope.effect(() => {
    const down = client.state.value === 'disconnected';
    reconnect.hidden = !down;
    reason.textContent = down ? (client.lastError.value ?? '') : '';
    reason.hidden = !reason.textContent;
    reason.title = reason.textContent;
  });
  const calling = callButtons(scope, options.calls, () => active.value, chat);
  const searchButton = h('button', { type: 'button', class: 'icon-button', 'aria-label': t('search.heading'), title: t('search.heading'), 'aria-keyshortcuts': 'Control+Shift+F', onclick: () => search() }, icon('search'));
  // The connection is gone: say so where one reads, with what still works.
  const offline = h('p', { class: 'offline-note' }, icon('offline'), h('span', {}));
  let wasConnected = client.state.peek() === 'connected';
  scope.effect(() => {
    const { value: state } = client.state;
    if (state === 'connected') wasConnected = true;
    offline.hidden = state === 'connected' || !wasConnected;
    offline.lastElementChild!.textContent = t(state === 'disconnected' ? 'state.offline' : 'state.recovering');
  });
  const header = h('header', { class: 'topbar' }, menuButton, h('div', { class: 'titles' }, title, topic), reason, reconnect, calling, lockButton(scope, chat, () => active.value), searchButton, manageButton, membersButton, leaveButton);

  // ----- members ------------------------------------------------------------

  const membersPanel = memberList(scope, chat, () => active.value, (nick, channel) => {
    if (narrow.peek()) membersOpen.value = false;
    openProfileCard(chat, nick, { message: () => chat.openQuery(nick), channel });
  });

  // ----- main pane ------------------------------------------------------------

  const paneHost = h('div', { class: 'pane-host' });
  let paneScope: Scope | null = null;
  let paneFor: Buffer | null = null;
  scope.effect(() => {
    const buf = active.value;
    if (buf === paneFor) return;
    paneScope?.dispose();
    paneScope = new Scope();
    paneFor = buf;
    paneHost.replaceChildren(
      messagePane(paneScope, { chat, showEvents: () => showEvents.value, markdown: () => markdown.value, canUpload: options.canUpload, uploadTarget: options.uploadTarget, search, help, channels, bots: () => openBots(chat, buf, scope) }, buf),
    );
    chat.markRead(buf);
  });
  scope.onCleanup(() => paneScope?.dispose());

  // ----- toasts -------------------------------------------------------------

  // Each toast is added and removed on its own, so a live region reads it
  // once, and errors at once.
  const politeToasts = h('div', { role: 'status' });
  const errorToasts = h('div', { role: 'alert' });
  const toasts = h('div', { class: 'toasts' }, politeToasts, errorToasts);
  const shown = new Map<number, HTMLElement>();
  scope.effect(() => {
    const wanted = chat.toasts.value;
    for (const [id, el] of shown) {
      if (wanted.some((toast) => toast.id === id)) continue;
      el.remove();
      shown.delete(id);
    }
    for (const toast of wanted) {
      if (shown.has(toast.id)) continue;
      const { action } = toast;
      const el = h('div', { class: `toast ${toast.kind}` }, h('span', {}, toast.text), action ? h('button', { type: 'button', class: 'link', onclick: () => {
        chat.dismissToast(toast.id);
        action.run();
      } }, action.label) : null, h('button', { type: 'button', class: 'icon-button', 'aria-label': t('nav.dismiss'), title: t('nav.dismiss'), onclick: () => chat.dismissToast(toast.id) }, icon('close')));
      shown.set(toast.id, el);
      (toast.kind === 'error' ? errorToasts : politeToasts).append(el);
    }
  });

  // ----- keys of channels ----------------------------------------------------

  // One question at a time; the next once this one is answered.
  let asking = '';
  scope.effect(() => {
    const [channel] = chat.keyWanted.value;
    if (!channel || channel === asking) return;
    asking = channel;
    // (Not from within the effect: the answer changes what it reads. And
    // the app may just be being built.)
    queueMicrotask(() => {
      if (!shell.isConnected) return;
      askForKey(channel, (key) => {
        asking = '';
        if (shell.isConnected) chat.answerKey(channel, key);
      }, scope);
    });
  });

  // ----- first steps --------------------------------------------------------

  // Nowhere yet: what one can do, instead of the server's log alone.
  const step = (iconName: Parameters<typeof icon>[0], text: string, hint: string, act: () => void) =>
    h('li', {}, h('button', { type: 'button', class: 'step', onclick: act }, icon(iconName), h('span', {}, h('strong', {}, text), h('span', { class: 'muted small' }, hint))));
  const welcome = h(
    'section',
    { class: 'welcome', 'aria-labelledby': 'welcome-heading' },
    h('h2', { id: 'welcome-heading' }, t('welcome.heading', { network: options.network })),
    h(
      'ul',
      {},
      step('hash', t('welcome.join'), t('welcome.joinHint'), switcher),
      step('user', t('welcome.profile'), t('welcome.profileHint'), () => openSettings('profile')),
      step('bell', t('welcome.notifications'), t('welcome.notificationsHint'), () => openSettings('notifications')),
      step('keyboard', t('welcome.shortcuts'), t('welcome.shortcutsHint'), help),
    ),
  );
  scope.effect(() => {
    welcome.hidden = active.value.kind !== 'server' || chat.buffers.value.some((b) => b.kind !== 'server');
  });

  // ----- settings -----------------------------------------------------------

  const settings = h('dialog', { class: 'settings', 'aria-label': t('settings.heading') });
  chat.encryption.onSettings = () => openSettings('security');
  scope.onCleanup(() => (chat.encryption.onSettings = null));
  let trap: ReturnType<typeof trapFocus> | null = null;
  let settingsScope: Scope | null = null;
  const openSettings = (tab?: SettingsTab) => {
    settingsScope?.dispose();
    settingsScope = new Scope();
    settings.replaceChildren(
      settingsView(
        settingsScope,
        { chat, calls: options.calls, shortcuts: help, uploadTarget: options.uploadTarget, theme, applyTheme, density, showEvents, markdown, logout: options.logout, ...(options.accountEvents ? { accountEvents: options.accountEvents } : {}), ...(options.accountOffer ? { accountOffer: options.accountOffer } : {}), ...(options.relocalize ? { relocalize: options.relocalize } : {}) },
        () => settings.close(),
        tab,
      ),
    );
    settings.showModal();
    trap = trapFocus(settings);
  };
  const closeSettings = () => {
    if (trap) releaseFocus(trap);
    trap = null;
    settingsScope?.dispose();
    settingsScope = null;
  };
  settings.addEventListener('close', closeSettings);
  // The app can be rebuilt with the dialog open (a language change): a
  // removed dialog fires no `close`, so its focus trap is released here.
  scope.onCleanup(closeSettings);
  settings.addEventListener('click', (e) => {
    if (e.target === settings) settings.close();
  });
  settings.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && settings.open) {
      e.preventDefault();
      settings.close();
    }
  });

  // ----- layout and drawers ---------------------------------------------------

  const scrim = h('div', { class: 'scrim', onclick: () => { sidebarOpen.value = false; if (narrow.peek()) membersOpen.value = false; } });
  const main = h('main', { class: 'main' }, header, offline, callPanel(scope, options.calls, chat), welcome, paneHost);
  const shell = h(
    'div',
    { class: 'shell' },
    h('a', { class: 'skip', href: '#messages' }, t('app.skip')),
    sidebar,
    main,
    membersPanel,
    scrim,
    ringingView(scope, options.calls, options.open),
    toasts,
    settings,
  );
  scope.effect(() => {
    const isNarrow = narrow.value;
    shell.classList.toggle('narrow', isNarrow);
    shell.classList.toggle('sidebar-open', isNarrow && sidebarOpen.value);
    const showMembers = membersOpen.value && active.value.kind === 'channel';
    shell.classList.toggle('members-open', showMembers);
    scrim.hidden = !(isNarrow && (sidebarOpen.value || showMembers));
  });
  // Closed drawers are off screen: not for the keyboard or a screen reader
  // either. An open one takes the focus, and gives it back.
  let opener: HTMLElement | null = null;
  scope.effect(() => {
    const isNarrow = narrow.value;
    const left = isNarrow && sidebarOpen.value;
    const right = isNarrow && membersOpen.value && active.value.kind === 'channel';
    const within = document.activeElement;
    sidebar.inert = isNarrow && !left;
    membersPanel.inert = isNarrow && !right;
    main.inert = left || right;
    if (left || right) {
      if (within instanceof HTMLElement && main.contains(within)) opener = within;
      (left ? sidebar : membersPanel).querySelector<HTMLElement>('button')?.focus();
    } else if (opener) {
      if (opener.isConnected && (!document.activeElement || document.activeElement === document.body)) opener.focus();
      opener = null;
    }
  });
  // On phones the member drawer starts closed.
  if (narrow.peek()) membersOpen.value = false;

  /** What Ctrl (or ⌘) with this key does. */
  const shortcut = (e: KeyboardEvent): (() => void) | undefined => {
    const key = `${e.shiftKey ? 'shift+' : ''}${e.key.toLowerCase()}`;
    // On some keyboards `/` itself takes Shift.
    if (e.key === '/') return help;
    return new Map<string, () => void>([['k', switcher], ['shift+f', () => search()], [',', () => openSettings()]]).get(key);
  };
  /** Go `by` conversations on; with `unread`, only where something is. */
  const goBy = (by: 1 | -1, unread: boolean) => {
    const list = chat.buffers.peek();
    const at = list.indexOf(active.peek());
    const order = list.map((_, i) => list[(at + by * (i + 1) + 2 * list.length) % list.length]);
    const next = order.find((b) => b && (!unread || b.unread.peek() > 0));
    if (next) chat.select(chat.key(next.name.peek()));
  };
  const closePanels = () => {
    // Focus can leave the dialog (e.g. after a passkey prompt).
    if (settings.open) settings.close();
    sidebarOpen.value = false;
    if (narrow.peek()) membersOpen.value = false;
  };
  const onKey = (e: KeyboardEvent) => {
    if (e.key === 'Escape') closePanels();
    // An open dialog keeps the keyboard to itself.
    if (document.querySelector('dialog[open]')) return;
    const act = commandKey(e) && !e.altKey ? shortcut(e) : undefined;
    if (act) {
      e.preventDefault();
      act();
    } else if (e.altKey && !e.ctrlKey && !e.metaKey && (e.key === 'ArrowUp' || e.key === 'ArrowDown')) {
      e.preventDefault();
      goBy(e.key === 'ArrowDown' ? 1 : -1, e.shiftKey);
    }
  };
  document.addEventListener('keydown', onKey);
  scope.onCleanup(() => document.removeEventListener('keydown', onKey));

  // Edge swipes open the drawers on touch devices.
  let touchX = 0;
  let touchY = 0;
  shell.addEventListener('touchstart', (e) => {
    touchX = e.touches[0]?.clientX ?? 0;
    touchY = e.touches[0]?.clientY ?? 0;
  }, { passive: true });
  shell.addEventListener('touchend', (e) => {
    const touch = e.changedTouches[0];
    if (!touch || !narrow.peek()) return;
    const dx = touch.clientX - touchX;
    if (Math.abs(touch.clientY - touchY) > 60) return;
    if (dx > 70 && touchX < 30) sidebarOpen.value = true;
    else if (dx < -70 && sidebarOpen.peek()) sidebarOpen.value = false;
    else if (dx < -70 && touchX > window.innerWidth - 30 && active.peek().kind === 'channel') membersOpen.value = true;
    else if (dx > 70 && membersOpen.peek()) membersOpen.value = false;
  }, { passive: true });

  if (options.settingsTab) {
    const tab = options.settingsTab;
    // Once the shell is in the document (a dialog opens only there).
    setTimeout(() => {
      if (shell.isConnected) openSettings(tab);
    });
  }

  return shell;
}
