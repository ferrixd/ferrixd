/** Notifications of the page itself, while nobody looks at it. */

export interface Note {
  title: string;
  body?: string;
  /** A newer notification with the same tag replaces the older one: the
   * conversation, as in the service worker's push notifications. */
  tag: string;
  /** The conversation a click opens. */
  target: string;
  /** Stays until it is answered. */
  sticky?: boolean;
}

/**
 * Show `note`; a click opens its conversation. The service worker shows it
 * where there is one: browsers on phones know no other way, and a click
 * then finds the page again (`notificationclick` in `sw.js`). `open` is for
 * the way without it. Never throws: a message is handled the same whether
 * or not it can be announced.
 */
export async function notify(note: Note, open: (target: string) => void): Promise<void> {
  try {
    if (!('Notification' in globalThis) || Notification.permission !== 'granted' || document.visibilityState === 'visible') return;
    const options = {
      ...(note.body ? { body: note.body } : {}),
      ...(note.sticky ? { requireInteraction: true } : {}),
      tag: note.tag,
      icon: '/icon-192.png',
      badge: '/badge-96.png',
      data: { target: note.target },
    };
    const registration = await (navigator as Partial<Navigator>).serviceWorker?.getRegistration().catch(() => undefined);
    if (registration?.active) {
      await registration.showNotification(note.title, options);
      return;
    }
    const shown = new Notification(note.title, options);
    shown.onclick = () => {
      window.focus();
      open(note.target);
      shown.close();
    };
  } catch (err) {
    console.warn('notification not shown', err);
  }
}
