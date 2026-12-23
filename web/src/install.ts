/**
 * Installing the web client as an app. Chromium browsers hand the page an
 * event to offer it with; Safari and Firefox leave it to their own menus,
 * so there the way is described instead.
 */

import { signal } from '@bquery/bquery/reactive';

interface InstallPrompt extends Event {
  prompt(): Promise<{ outcome: 'accepted' | 'dismissed' }>;
}

const offer = signal<InstallPrompt | null>(null);

/** The app runs in its own window already. */
export function installed(): boolean {
  return matchMedia('(display-mode: standalone)').matches || (navigator as Navigator & { standalone?: boolean }).standalone === true;
}

/** Call once, early: the event comes before anything asks for it. */
export function watchInstall(): void {
  window.addEventListener('beforeinstallprompt', (e) => {
    e.preventDefault();
    offer.value = e as InstallPrompt;
  });
  window.addEventListener('appinstalled', () => (offer.value = null));
}

export type InstallWay = 'installed' | 'prompt' | 'ios' | 'menu';

/** How the app can be installed here (reactive). */
export function installWay(): InstallWay {
  if (offer.value) return 'prompt';
  if (installed()) return 'installed';
  // iPads call themselves Macs, but have a touch screen.
  const ios = /iPhone|iPad|iPod/.test(navigator.userAgent) || (/Macintosh/.test(navigator.userAgent) && navigator.maxTouchPoints > 1);
  return ios ? 'ios' : 'menu';
}

/** Show the browser's own question; whether the user agreed. */
export async function install(): Promise<boolean> {
  const event = offer.peek();
  if (!event) return false;
  // An event can be used once.
  offer.value = null;
  return (await event.prompt()).outcome === 'accepted';
}
