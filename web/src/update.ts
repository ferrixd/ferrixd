/**
 * Notices that the server now serves a newer build of this client (after an
 * upgrade, open tabs and installed apps keep running the old one) and offers
 * to reload. Nothing reloads by itself, and the offer waits while the user is
 * in a call or has something unsent.
 *
 * Every build stamps an ID into `index.html` (see `vite.config.ts`). A page
 * compares its own with the one in the document the server has now. The
 * service worker loads documents from the network first, so a reload always
 * brings the new build; this works without a service worker too.
 */

import { effect, signal } from '@bquery/bquery/reactive';

import { t } from './i18n';
import { h } from './ui/dom';

/** Between two checks of an open tab. */
const CHECK_MS = 30 * 60 * 1000;
/** Not more often than this, however often the tab is shown. */
const MIN_GAP_MS = 60 * 1000;
/** How long "Later" lasts. */
const SNOOZE_MS = 4 * 60 * 60 * 1000;
/** The user must have been idle (no call, nothing unsent) this long. */
const QUIET_MS = 10 * 1000;
const POLL_MS = 1000;

const META = /<meta name="ferrix-build" content="([0-9a-f]{12})"/;

/** The build ID of an `index.html`, or null (a development build, or a page
 * that is not this client). */
export function buildOf(html: string): string | null {
  return META.exec(html)?.[1] ?? null;
}

export class UpdateWatcher {
  /** Whether the server has another build than the one running. */
  readonly available = signal(false);
  private last = -Infinity;

  constructor(private readonly running: string | null) {}

  /** Ask the server which build it has. Failures change nothing. */
  async check(): Promise<void> {
    if (!this.running || this.available.peek()) return;
    const now = Date.now();
    if (now - this.last < MIN_GAP_MS) return;
    this.last = now;
    let served: string | null = null;
    try {
      const response = await fetch('/', { cache: 'no-store', credentials: 'omit', signal: AbortSignal.timeout(10_000) });
      if (response.ok) served = buildOf(await response.text());
    } catch {
      // Offline, or the server is restarting.
    }
    // No answer: the next occasion (a reconnect, say) may ask at once.
    if (!served) this.last = -Infinity;
    else if (served !== this.running) this.available.value = true;
  }

  /** Check regularly, and whenever the tab is shown or the network is back. */
  start(): void {
    if (!this.running) return;
    setInterval(() => void this.check(), CHECK_MS);
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState === 'visible') void this.check();
    });
    window.addEventListener('online', () => void this.check());
  }
}

/** Whether something on the page would be lost or disturbed: an open dialog,
 * a running recording, a chosen reply, or a text field in use. */
export function pageBusy(): boolean {
  if (document.querySelector('dialog[open], .recording-bar, .reply-banner:not([hidden])')) return true;
  if ([...document.querySelectorAll('textarea')].some((field) => field.value.trim())) return true;
  const field = document.activeElement;
  return field instanceof HTMLInputElement && !['button', 'checkbox', 'radio', 'submit'].includes(field.type) && field.value !== '';
}

/**
 * Show the offer to reload while an update is available and `busy` has been
 * false for a moment. It never takes the focus.
 */
export function updatePrompt(watcher: UpdateWatcher, busy: () => boolean, reload: () => void = () => location.reload()): void {
  let host: HTMLElement | null = null;
  let hideUntil = 0;
  let quietSince = Infinity;
  const hide = () => {
    host?.replaceChildren();
  };
  const offer = () =>
    h(
      'div',
      { class: 'update-prompt' },
      h('span', {}, t('update.available')),
      h('button', {
        type: 'button',
        class: 'primary',
        onclick: () => {
          // A call or a text may have begun since the last look.
          if (busy()) hide();
          else reload();
        },
      }, t('update.reload')),
      h('button', { type: 'button', onclick: () => { hideUntil = Date.now() + SNOOZE_MS; hide(); } }, t('update.later')),
    );
  const poll = () => {
    const now = Date.now();
    if (busy()) {
      quietSince = Infinity;
      hide();
      return;
    }
    quietSince = Math.min(quietSince, now);
    if (now < hideUntil || now - quietSince < QUIET_MS) return;
    if (!host) {
      // Outside the app's own element, which is replaced as a whole. The
      // live region has to exist before its text does.
      host = h('div', { class: 'update-host', role: 'status' });
      document.body.append(host);
    }
    if (!host.childElementCount) host.append(offer());
  };
  let timer: ReturnType<typeof setInterval> | undefined;
  effect(() => {
    if (watcher.available.value) timer ??= setInterval(poll, POLL_MS);
  });
}
