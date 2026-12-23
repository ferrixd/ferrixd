/** Incoming calls: the card to accept or decline, its ring tone and the
 * notification when the page is not in view. */

import type { CallManager } from '../calls/manager';
import { t } from '../i18n';
import { type Scope, h, icon } from './dom';
import { nickColour } from './messages';

/** Ringing calls and invitations, with an accessible accept/decline card
 * and a soft ring tone. */
export function ringingView(scope: Scope, calls: CallManager): HTMLElement {
  const host = h('div', { class: 'ringing-host' });
  let tone: { stop(): void } | null = null;
  const notified = new Set<string>();
  // Cards are kept per call id and only added or removed, never rebuilt or
  // moved: another call ending must not take the focus from this card's
  // buttons.
  const cards = new Map<string, HTMLElement>();
  const makeCard = (ring: (typeof calls.ringing.value)[number]): HTMLElement => {
    const text =
      ring.kind === 'group'
        ? t('call.invited', { nick: ring.from, channel: ring.channel ?? '' })
        : t(ring.video ? 'call.incomingVideo' : 'call.incoming', { nick: ring.from });
    const accept = h('button', { type: 'button', class: 'accept', onclick: () => void calls.accept(ring.id, false) }, icon('phone'), t('call.accept'));
    const card = h(
      'div',
      { class: 'ringing card', role: 'alertdialog', 'aria-label': text },
      h('span', { class: `avatar c${nickColour(ring.from)}`, 'aria-hidden': 'true' }, ring.from.slice(0, 1).toUpperCase()),
      h('p', {}, text),
      h(
        'div',
        { class: 'row' },
        accept,
        h('button', { type: 'button', class: 'accept', onclick: () => void calls.accept(ring.id, true) }, icon('video'), t('call.acceptVideo')),
        h('button', { type: 'button', class: 'decline', onclick: () => calls.reject(ring.id) }, icon('phone'), t('call.decline')),
      ),
    );
    if (!notified.has(ring.id)) {
      notified.add(ring.id);
      queueMicrotask(() => accept.focus());
      notify(text, ring.id);
    }
    return card;
  };
  scope.effect(() => {
    const list = calls.ringing.value;
    const live = new Set(list.map((r) => r.id));
    for (const [id, card] of cards) {
      if (!live.has(id)) {
        card.remove();
        cards.delete(id);
      }
    }
    list.forEach((ring, index) => {
      let card = cards.get(ring.id);
      if (!card) {
        card = makeCard(ring);
        cards.set(ring.id, card);
      }
      const at = host.children[index] ?? null;
      if (at !== card) host.insertBefore(card, at);
    });
    if (list.length && !tone) {
      tone = ringTone();
      buzz(true);
    }
    if (!list.length && tone) {
      tone.stop();
      tone = null;
      buzz(false);
    }
  });
  scope.onCleanup(() => {
    tone?.stop();
    if (tone) buzz(false);
  });
  return host;
}

/** Phones ring by vibrating, too (where the browser allows it). */
function buzz(on: boolean): void {
  try {
    (navigator as Partial<Navigator>).vibrate?.(on ? [400, 300, 400, 1400, 400, 300, 400] : 0);
  } catch {
    // Not allowed before the first touch.
  }
}

function notify(text: string, tag: string): void {
  if (typeof Notification === 'undefined' || Notification.permission !== 'granted' || document.visibilityState === 'visible') return;
  const n = new Notification(text, { tag, icon: '/icon.svg', requireInteraction: true });
  n.onclick = () => {
    window.focus();
    n.close();
  };
}

/** Frequency, start and length of the notes: someone calls us, and the
 * tone we hear while it rings at the other end. */
const RING = [[480, 0, 0.2], [620, 0.25, 0.2]] as const;
export const RINGBACK = [[425, 0, 1]] as const;

/** A quiet ring tone (no audio asset needed). */
export function ringTone(notes: readonly (readonly [number, number, number])[] = RING, every = 2500): { stop(): void } {
  const Ctx = (globalThis as { AudioContext?: typeof AudioContext }).AudioContext;
  if (!Ctx) return { stop: () => undefined };
  let ctx: AudioContext | null = null;
  try {
    ctx = new Ctx();
  } catch {
    return { stop: () => undefined };
  }
  const beep = () => {
    if (!ctx || ctx.state === 'closed') return;
    for (const [freq, at, length] of notes) {
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      osc.frequency.value = freq;
      gain.gain.value = 0.05;
      osc.connect(gain).connect(ctx.destination);
      osc.start(ctx.currentTime + at);
      osc.stop(ctx.currentTime + at + length);
    }
  };
  beep();
  const timer = setInterval(beep, every);
  return {
    stop: () => {
      clearInterval(timer);
      void ctx?.close().catch(() => undefined);
      ctx = null;
    },
  };
}
