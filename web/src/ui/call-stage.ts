/**
 * The pictures of a call: one tile per person and per shared screen, the
 * grid that fits them into the space there is, and the self view that can
 * be moved out of the way.
 */

import type { Tile } from '../calls/manager';
import { t } from '../i18n';
import { h, icon } from './dom';
import { nickColour } from './messages';

/** The number of columns that shows `count` tiles as large as possible in
 * `width` × `height`, with `gap` between them. */
export function bestColumns(count: number, width: number, height: number, gap = 10, aspect = 16 / 9): number {
  let best = 1;
  let most = 0;
  for (let columns = 1; columns <= Math.max(1, count); columns++) {
    const rows = Math.ceil(count / columns);
    const w = (width - gap * (columns - 1)) / columns;
    const tall = (height - gap * (rows - 1)) / rows;
    // The picture's width in such a tile, whichever side limits it.
    const size = Math.min(w, tall * aspect);
    if (size > most + 0.5) {
      most = size;
      best = columns;
    }
  }
  return best;
}

export type Corner = 'top-left' | 'top-right' | 'bottom-left' | 'bottom-right';
export const CORNERS: readonly Corner[] = ['top-right', 'bottom-right', 'bottom-left', 'top-left'];

/** The corner of a `width` × `height` area that (x, y) is nearest to. */
export function nearestCorner(x: number, y: number, width: number, height: number): Corner {
  return `${y < height / 2 ? 'top' : 'bottom'}-${x < width / 2 ? 'left' : 'right'}`;
}

/** Drag `el` within `area`; it snaps to the corner it is dropped nearest to. */
export function draggable(el: HTMLElement, area: () => HTMLElement, drop: (corner: Corner) => void, when: () => boolean): void {
  let start: { x: number; y: number } | null = null;
  el.addEventListener('pointerdown', (e) => {
    if (!when() || e.button !== 0 || (e.target as Element).closest('button')) return;
    start = { x: e.clientX, y: e.clientY };
    el.setPointerCapture?.(e.pointerId);
  });
  el.addEventListener('pointermove', (e) => {
    if (start) el.style.translate = `${e.clientX - start.x}px ${e.clientY - start.y}px`;
  });
  const end = (e: PointerEvent) => {
    if (!start) return;
    const moved = Math.hypot(e.clientX - start.x, e.clientY - start.y) > 8;
    start = null;
    if (moved && e.type === 'pointerup') {
      const box = el.getBoundingClientRect();
      const around = area().getBoundingClientRect();
      drop(nearestCorner(box.left + box.width / 2 - around.left, box.top + box.height / 2 - around.top, around.width, around.height));
    }
    el.style.translate = '';
  };
  el.addEventListener('pointerup', end);
  el.addEventListener('pointercancel', end);
}

export interface TileView {
  root: HTMLElement;
  video: HTMLVideoElement;
  label: HTMLElement;
  state: HTMLElement;
  avatar: HTMLElement;
  /** Shows this one large. */
  pin: HTMLButtonElement;
}

const pinButton = () => h('button', { type: 'button', class: 'icon-button tile-button tile-pin' }, icon('thumbtack'));

/** A shared screen, shown whole (not cropped) above the people, with its
 * sound (a speaker toggle mutes it locally). Our own share stays silent
 * here: we already hear what we share. */
export function screenView(self: boolean): TileView & { sound: HTMLButtonElement; moderate: (muted: boolean) => void } {
  const video = h('video', { autoplay: true, playsinline: true });
  video.muted = true;
  const label = h('span', { class: 'tile-name' });
  const state = h('span', { class: 'tile-state' });
  const avatar = h('span', { hidden: true });
  const sound = h('button', { type: 'button', class: 'icon-button tile-button tile-sound', hidden: true });
  let silenced = false;
  // A moderator's mute silences the sharer's screen sound too.
  let moderated = false;
  const paint = () => {
    sound.replaceChildren(icon(silenced ? 'volumeOff' : 'volume'));
    sound.title = silenced ? t('call.screenSoundOn') : t('call.screenSoundOff');
    sound.setAttribute('aria-label', sound.title);
    sound.setAttribute('aria-pressed', String(silenced));
    video.muted = self || silenced || moderated;
  };
  sound.addEventListener('click', () => {
    silenced = !silenced;
    paint();
  });
  paint();
  const pin = pinButton();
  const root = h('li', { class: 'tile screen has-video' }, video, h('div', { class: 'tile-caption' }, label, state, sound), pin);
  const moderate = (muted: boolean) => {
    if (moderated === muted) return;
    moderated = muted;
    paint();
  };
  return { root, video, label, state, avatar, pin, sound, moderate };
}

export function tileView(tile: Tile): TileView {
  const video = h('video', { autoplay: true, playsinline: true });
  video.muted = tile.self;
  const avatar = h('span', { class: `avatar c${nickColour(tile.nick)}`, 'aria-hidden': 'true' }, tile.nick.slice(0, 1).toUpperCase());
  const label = h('span', { class: 'tile-name' });
  const state = h('span', { class: 'tile-state' });
  const pin = pinButton();
  const root = h('li', { class: 'tile' }, video, avatar, h('div', { class: 'tile-caption' }, label, state), pin);
  return { root, video, label, state, avatar, pin };
}
