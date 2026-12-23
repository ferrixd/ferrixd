/**
 * The call UI: header buttons and the call panel (tiles, controls,
 * participants and moderation). The panel sits above the messages, fills
 * the conversation, or shrinks to a small window, so the text chat stays
 * usable. The preview is in `call-preview.ts`, incoming calls in
 * `call-ringing.ts`, the tiles in `call-stage.ts`.
 */

import { computed, persistedSignal, signal } from '@bquery/bquery/reactive';

import type { ActiveCall, CallManager, Privacy, Tile } from '../calls/manager';
import { hasRearCamera, setOutput } from '../calls/media';
import { CallPlatform } from '../calls/platform';
import { t } from '../i18n';
import type { Buffer, Chat } from '../state';
import { devicesDialog, previewDialog } from './call-preview';
import { RINGBACK, ringTone } from './call-ringing';
import { CORNERS, type Corner, type TileView, bestColumns, draggable, screenView, tileView } from './call-stage';
import { type Scope, h, icon } from './dom';
import { nickColour } from './messages';

export { previewDialog } from './call-preview';
export { ringingView } from './call-ringing';

/** A translation with a fallback when the key is unknown. */
function tr(key: string, params: Record<string, string | number> = {}, fallback = 'call.ended.error'): string {
  const text = t(key, params);
  return text === key ? t(fallback, params) : text;
}

function duration(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  const mm = String(Math.floor((s % 3600) / 60)).padStart(2, '0');
  const ss = String(s % 60).padStart(2, '0');
  return s >= 3600 ? `${Math.floor(s / 3600)}:${mm}:${ss}` : `${mm}:${ss}`;
}

// ----- header buttons --------------------------------------------------------

/** Call buttons for the top bar; they follow the active buffer. */
export function callButtons(scope: Scope, calls: CallManager, active: () => Buffer, chat: Chat): HTMLElement {
  const audio = h('button', { type: 'button', class: 'icon-button', 'aria-label': t('call.audioCall'), title: t('call.audioCall') }, icon('phone'));
  const video = h('button', { type: 'button', class: 'icon-button', 'aria-label': t('call.videoCall'), title: t('call.videoCall') }, icon('video'));
  const join = h('button', { type: 'button', class: 'join-call', 'aria-label': t('call.joinChannel', { count: 0 }) }, icon('phone'), h('span', {}));
  const wrap = h('div', { class: 'call-buttons' }, join, audio, video);
  const start = (withVideo: boolean) => {
    const buf = active();
    if (buf.kind === 'query') previewDialog(calls, { kind: 'direct', target: buf.name.peek(), video: withVideo });
    else if (buf.kind === 'channel') previewDialog(calls, { kind: 'start', target: buf.name.peek(), video: withVideo });
  };
  audio.addEventListener('click', () => start(false));
  video.addEventListener('click', () => start(true));
  join.addEventListener('click', () => {
    const running = calls.channelCalls.peek().get(chat.key(active().name.peek()));
    if (running) previewDialog(calls, { kind: 'join', target: running.id, label: running.channel, video: running.media === 'video' });
  });
  scope.effect(() => {
    const buf = active();
    const call = calls.call.value;
    const running = buf.kind === 'channel' ? calls.channelCalls.value.get(chat.key(buf.name.value)) : undefined;
    const client = calls.client;
    // A server that wants an account for calls refuses one without: no
    // buttons then (rather than ones that fail), nor for a query with
    // oneself.
    const allowed = !(calls.info.value?.requireAccount && !client.account.value);
    const self = buf.kind === 'query' && client.fold(buf.name.value) === client.fold(client.nick.value);
    const usable =
      client.state.value === 'connected' && calls.available() && allowed && !self && (buf.kind === 'query' || (buf.kind === 'channel' && buf.joined.value && calls.groupAvailable()));
    const inThis = call?.kind === 'group' && running && call.id === running.id;
    wrap.hidden = !usable;
    join.hidden = !running || !!inThis;
    if (running) {
      (join.lastChild as HTMLElement).textContent = t('call.joinChannel', { count: running.count });
      join.setAttribute('aria-label', t('call.joinLabel', { channel: running.channel, count: running.count }));
    }
    audio.hidden = video.hidden = !!running;
    const label = buf.kind === 'channel' ? ['call.startChannel', 'call.startChannelVideo'] : ['call.audioCall', 'call.videoCall'];
    audio.title = t(label[0] ?? '');
    video.title = t(label[1] ?? '');
    audio.setAttribute('aria-label', audio.title);
    video.setAttribute('aria-label', video.title);
    audio.disabled = video.disabled = !!call;
  });
  return wrap;
}

// ----- the call panel ---------------------------------------------------------

/** How much room the call takes: above the messages, all of the
 * conversation's, or a small window over it. */
export type CallView = 'docked' | 'full' | 'mini';

/** Controls the small view leaves out (as in styles.css). */
const NOT_IN_MINI = '.ctl-devices, .ctl-people, .ctl-hand, .ctl-flip, .ctl-screen';
const selfCorner = persistedSignal<Corner>('ferrix.callSelfCorner', 'top-right');
const layout = persistedSignal<'grid' | 'speaker'>('ferrix.callLayout', 'grid');

/** The panel shown while in a call. */
export function callPanel(scope: Scope, calls: CallManager, chat: Chat): HTMLElement {
  const phone = () => matchMedia('(max-width: 899px), (max-height: 500px)').matches;
  const view = signal<CallView>('docked');
  const showPeople = signal(false);
  const showSelf = signal(true);
  /** What is shown large: a tile's id, or `screen ` and one. */
  const pinned = signal<string | null>(null);
  const now = signal(Date.now());
  const clock = setInterval(() => (now.value = Date.now()), 1000);
  scope.onCleanup(() => clearInterval(clock));
  const platform = new CallPlatform();
  scope.onCleanup(() => platform.stop());
  const call = computed<ActiveCall | null>(() => calls.call.value);

  const title = h('h2', { class: 'call-title' });
  const status = h('span', { class: 'call-status' });
  const spoken = h('span', { class: 'sr-only', role: 'status' });
  const grid = h('ul', { class: 'tiles', 'aria-label': t('call.people') });
  const waiting = h('div', { class: 'call-waiting', hidden: true }, h('span', { class: 'avatar', 'aria-hidden': 'true' }), h('p', {}));
  const showSelfButton = h('button', { type: 'button', class: 'call-chip show-self', hidden: true, onclick: () => {
    showSelf.value = true;
    selfTools.querySelector('button')?.focus();
  } }, icon('user'), t('call.selfShow'));
  const stage = h('div', { class: 'call-stage' }, grid, waiting, showSelfButton);
  const views = new Map<string, TileView>();
  const screens = new Map<string, ReturnType<typeof screenView>>();
  const lock = h('span', { class: 'call-lock', role: 'img' });

  // ----- controls -----

  /** A large button with its name below. `label` is the full name for
   * screen readers and the tooltip; it contains the visible one. */
  const control = (cls: string, act: () => void, shortcut?: string) => {
    const face = h('span', { class: 'ctl-face' });
    const caption = h('span', { class: 'ctl-label', 'aria-hidden': 'true' });
    const button = h('button', { type: 'button', class: `ctl ${cls}`, onclick: act, ...(shortcut ? { 'aria-keyshortcuts': shortcut } : {}) }, face, caption);
    const paint = (iconName: string, short: string, label: string) => {
      face.replaceChildren(icon(iconName));
      caption.textContent = short;
      button.setAttribute('aria-label', label);
      button.title = shortcut ? `${label} (${shortcut})` : label;
    };
    return { button, paint };
  };
  const mic = control('ctl-mic', () => void calls.toggleAudio(), 'Alt+M');
  const cam = control('ctl-cam', () => void calls.toggleVideo(), 'Alt+V');
  const flip = control('ctl-flip', () => void calls.flipCamera());
  const screen = control('ctl-screen', () => void calls.toggleScreen(), 'Alt+S');
  const hand = control('ctl-hand', () => calls.toggleHand(), 'Alt+H');
  const people = control('ctl-people', () => (showPeople.value = !showPeople.peek()), 'Alt+P');
  const devices = control('ctl-devices', () => devicesDialog(calls, scope));
  const hangup = control('hangup', () => calls.hangup());
  hangup.paint('phone', t('call.hangup'), t('call.hangup'));
  people.button.setAttribute('aria-controls', 'call-people');
  flip.paint('flip', t('call.flipShort'), t('call.flip'));
  devices.paint('sliders', t('call.devices'), t('call.devices'));

  const headButton = (iconName: string, label: string, act: () => void) =>
    h('button', { type: 'button', class: 'icon-button', 'aria-label': label, title: label, onclick: act }, icon(iconName));
  const layoutButton = headButton('grid', '', () => {
    pinned.value = null;
    layout.value = layout.peek() === 'grid' ? 'speaker' : 'grid';
  });
  const pipButton = headButton('pip', t('call.pip'), () => void togglePip());
  const fullscreenButton = headButton('expand', '', () => void toggleFullscreen());
  const fillButton = headButton('maximize', '', () => (view.value = view.peek() === 'full' ? 'docked' : 'full'));
  const shrink = headButton('minimize', '', () => (view.value = view.peek() === 'mini' ? (phone() ? 'full' : 'docked') : 'mini'));

  const peopleList = h('ul', { class: 'call-people', id: 'call-people' });
  const inviteInput = h('input', { placeholder: t('call.invitePlaceholder'), 'aria-label': t('call.invite'), autocapitalize: 'off', spellcheck: 'false' });
  const inviteForm = h(
    'form',
    {
      class: 'quick',
      onsubmit: (e: Event) => {
        e.preventDefault();
        const nick = inviteInput.value.trim();
        if (nick) calls.invite(nick);
        inviteInput.value = '';
      },
    },
    inviteInput,
    h('button', { type: 'submit', class: 'icon-button', 'aria-label': t('call.invite'), title: t('call.invite') }, icon('userPlus')),
  );
  const endAll = h('button', { type: 'button', class: 'link danger', onclick: () => {
    if (confirm(t('call.endForAllConfirm'))) calls.moderate('END');
  } }, t('call.endForAll'));
  const peoplePanel = h('div', { class: 'call-people-panel' }, peopleList, inviteForm, endAll);

  const panel = h(
    'section',
    { class: 'call-panel', 'aria-label': t('call.region') },
    h('header', { class: 'call-head' }, h('div', { class: 'titles' }, title, h('span', { class: 'call-sub' }, lock, status)), layoutButton, pipButton, fullscreenButton, fillButton, shrink),
    stage,
    peoplePanel,
    // Hanging up is set apart from the rest: not to be hit by accident.
    h('div', { class: 'call-controls', role: 'toolbar', 'aria-label': t('call.controls') }, h('div', { class: 'call-controls-main' }, mic.button, cam.button, flip.button, screen.button, hand.button, people.button, devices.button), hangup.button),
    spoken,
  );
  // One Tab stop for the toolbar, the arrow keys move within it.
  const toolbar = panel.querySelector<HTMLElement>('.call-controls')!;
  // (The small view shows only some of them.)
  const usableIn = () => [...toolbar.querySelectorAll<HTMLButtonElement>('button:not([hidden]):not(:disabled)')].filter((b) => !panel.classList.contains('minimized') || !b.matches(NOT_IN_MINI));
  toolbar.addEventListener('keydown', (e) => {
    const buttons = usableIn();
    const at = buttons.indexOf(e.target as HTMLButtonElement);
    const next = e.key === 'ArrowRight' ? at + 1 : e.key === 'ArrowLeft' ? at - 1 + buttons.length : e.key === 'Home' ? 0 : e.key === 'End' ? buttons.length - 1 : -1;
    if (at < 0 || next < 0) return;
    e.preventDefault();
    buttons[next % buttons.length]?.focus();
  });
  const rove = () => {
    const buttons = [...toolbar.querySelectorAll<HTMLButtonElement>('button')];
    const usable = usableIn();
    const current = usable.find((b) => b === document.activeElement) ?? usable.find((b) => b.tabIndex === 0) ?? usable[0];
    for (const b of buttons) b.tabIndex = b === current ? 0 : -1;
  };
  toolbar.addEventListener('focusin', rove);

  // ----- state of the call -----

  let shownCall: string | null = null;
  let ringback: { stop(): void } | null = null;
  scope.onCleanup(() => ringback?.stop());
  const unfocused = () => !document.activeElement || document.activeElement === document.body;
  const opened = () => {
    // A phone has no room for a call and the messages.
    view.value = phone() ? 'full' : 'docked';
    pinned.value = null;
    showPeople.value = false;
    showSelf.value = true;
    if (unfocused()) queueMicrotask(() => mic.button.focus({ preventScroll: true }));
  };
  const closed = () => {
    platform.stop();
    if (document.fullscreenElement === panel) void document.exitFullscreen();
    if (document.pictureInPictureElement && panel.contains(document.pictureInPictureElement)) void document.exitPictureInPicture();
    // The focus was on a button that is gone.
    if (panel.contains(document.activeElement) || document.activeElement === document.body) document.getElementById('messages')?.focus({ preventScroll: true });
  };
  scope.effect(() => {
    const c = call.value;
    panel.hidden = !c;
    const outgoing = c?.status === 'outgoing';
    if (outgoing && !ringback) ringback = ringTone(RINGBACK, 4000);
    if (!outgoing && ringback) {
      ringback.stop();
      ringback = null;
    }
    if (!c) {
      if (shownCall !== null) closed();
      shownCall = null;
      return;
    }
    if (shownCall === null) opened();
    shownCall = c.id;
    platform.start(c.peer, { hangup: () => calls.hangup(), toggleMicrophone: () => void calls.toggleAudio(), toggleCamera: () => void calls.toggleVideo() });
    title.textContent = c.peer;
    waiting.hidden = !outgoing;
    waiting.querySelector('.avatar')!.textContent = c.peer.slice(0, 1).toUpperCase();
    waiting.querySelector('.avatar')!.className = `avatar c${nickColour(c.peer)}`;
    waiting.querySelector('p')!.textContent = t('call.outgoing', { peer: c.peer });
    stage.classList.toggle('waiting', outgoing);
    const leave = c.kind === 'group' ? t('call.leave') : t('call.hangup');
    hangup.paint('phone', c.kind === 'group' ? t('call.leaveShort') : t('call.hangup'), leave);
    people.button.hidden = hand.button.hidden = inviteForm.hidden = c.kind !== 'group';
    screen.button.hidden = !calls.screenAvailable();
    rove();
  });
  // Read out as it changes; the running time is not.
  scope.effect(() => {
    const c = call.value;
    if (!c) return;
    const label = c.status === 'outgoing' ? t('call.outgoing', { peer: c.peer }) : t(`call.${c.status}`);
    spoken.textContent = label;
    panel.dataset.status = c.status;
  });
  scope.effect(() => {
    const c = call.value;
    if (!c) return;
    status.textContent = c.status === 'outgoing' ? t('call.outgoing', { peer: c.peer }) : c.status === 'connected' ? duration(now.value - c.since) : t(`call.${c.status}`);
  });
  // End-to-end encryption: a lock, and the safety code to compare.
  scope.effect(() => {
    const c = call.value;
    const code = calls.safety.value;
    const on = !!c?.e2ee;
    lock.replaceChildren(icon(on ? 'lock' : 'unlock'));
    lock.classList.toggle('on', on);
    const label = on ? (code ? `${t('call.e2eeOn')}. ${t('call.safetyCode', { code })}` : t('call.e2eeOn')) : t('call.e2eeOff');
    lock.setAttribute('aria-label', label);
    lock.title = label;
  });
  scope.effect(() => {
    const local = calls.local.value;
    mic.paint(local.audio ? 'mic' : 'micOff', t(local.audio ? 'call.muteShort' : 'call.unmuteShort'), t(local.audio ? 'call.mute' : 'call.unmute'));
    mic.button.classList.toggle('off', !local.audio);
    mic.button.disabled = local.muted;
    if (local.muted) mic.button.title = t('call.errors.mutedByModerator');
    cam.paint(local.video ? 'video' : 'videoOff', t('call.camShort'), t(local.video ? 'call.camOff' : 'call.camOn'));
    cam.button.classList.toggle('off', !local.video);
    flip.button.hidden = !local.video || !hasRearCamera(calls.present.value);
    screen.paint('monitor', t(local.screen ? 'call.screenStopShort' : 'call.screenShareShort'), t(local.screen ? 'call.screenStop' : 'call.screenShare'));
    screen.button.classList.toggle('active', local.screen);
    platform.state(local.audio, local.video);
    rove();
  });
  scope.effect(() => {
    const up = calls.raised(chat.client.nick.value);
    hand.paint('hand', t(up ? 'call.handDownShort' : 'call.handShort'), t(up ? 'call.handDown' : 'call.hand'));
    hand.button.classList.toggle('active', up);
  });
  scope.effect(() => {
    const size = view.value;
    const inCall = !!call.value;
    const mini = size === 'mini';
    panel.classList.toggle('minimized', mini);
    rove();
    panel.classList.toggle('full', size === 'full');
    // (The panel is put into the page after this first runs.)
    panel.closest('.main')?.classList.toggle('call-full', inCall && size === 'full');
    const label = (button: HTMLButtonElement, iconName: string, text: string) => {
      button.replaceChildren(icon(iconName));
      button.setAttribute('aria-label', text);
      button.title = text;
    };
    label(shrink, mini ? 'maximize' : 'minimize', t(mini ? 'call.expand' : 'call.minimize'));
    label(fillButton, size === 'full' ? 'reply' : 'maximize', t(size === 'full' ? 'call.showChat' : 'call.fill'));
    fillButton.hidden = mini || phone();
    label(layoutButton, layout.value === 'grid' ? 'user' : 'grid', t(layout.value === 'grid' ? 'call.layoutSpeaker' : 'call.layoutGrid'));
    layoutButton.hidden = mini;
    peoplePanel.hidden = !showPeople.value || mini;
    people.button.setAttribute('aria-expanded', String(showPeople.value && !mini));
  });
  // Off to another conversation: the call makes room for it.
  let conversation = chat.active.peek();
  scope.effect(() => {
    const active = chat.active.value;
    if (active === conversation) return;
    conversation = active;
    if (view.peek() === 'full') view.value = phone() ? 'mini' : 'docked';
  });

  // ----- full screen and picture in picture -----

  const canFullscreen = typeof panel.requestFullscreen === 'function' && document.fullscreenEnabled;
  const toggleFullscreen = async () => {
    try {
      if (document.fullscreenElement) await document.exitFullscreen();
      else await panel.requestFullscreen();
    } catch {
      // The browser refused: the call stays as it is.
    }
  };
  const paintFullscreen = () => {
    const on = document.fullscreenElement === panel;
    panel.classList.toggle('fullscreen', on);
    fullscreenButton.replaceChildren(icon('expand'));
    const text = t(on ? 'call.fullscreenEnd' : 'call.fullscreen');
    fullscreenButton.setAttribute('aria-label', text);
    fullscreenButton.title = `${text} (Alt+F)`;
    fullscreenButton.setAttribute('aria-keyshortcuts', 'Alt+F');
    fullscreenButton.hidden = !canFullscreen;
  };
  paintFullscreen();
  document.addEventListener('fullscreenchange', paintFullscreen);
  scope.onCleanup(() => document.removeEventListener('fullscreenchange', paintFullscreen));

  /** The picture to float over other windows: the large one, else whoever
   * speaks or simply has a camera on. */
  const pipSource = (): HTMLVideoElement | null => {
    const with_ = [...panel.querySelectorAll<HTMLElement>('.tile.has-video')];
    const tile = with_.find((x) => x.classList.contains('focused')) ?? with_.find((x) => x.classList.contains('speaking') && !x.classList.contains('self')) ?? with_.find((x) => !x.classList.contains('self'));
    return tile?.querySelector('video') ?? null;
  };
  const togglePip = async () => {
    try {
      if (document.pictureInPictureElement) await document.exitPictureInPicture();
      else await pipSource()?.requestPictureInPicture();
    } catch {
      calls.problem.value = 'pip';
    }
  };

  // ----- tiles -----

  const selfTools = h(
    'span',
    { class: 'self-tools' },
    h('button', { type: 'button', class: 'icon-button tile-button', 'aria-label': t('call.selfMove'), title: t('call.selfMove'), onclick: () => (selfCorner.value = CORNERS[(CORNERS.indexOf(selfCorner.peek()) + 1) % CORNERS.length] ?? 'top-right') }, icon('retry')),
    h('button', { type: 'button', class: 'icon-button tile-button', 'aria-label': t('call.selfHide'), title: t('call.selfHide'), onclick: () => {
      showSelf.value = false;
      showSelfButton.focus();
    } }, icon('minimize')),
  );
  const togglePin = (key: string) => (pinned.value = pinned.peek() === key ? null : key);
  const play = (video: HTMLVideoElement, stream: MediaStream | null) => {
    if (video.srcObject === stream) return;
    try {
      video.srcObject = stream;
    } catch {
      /* not a real MediaStream (tests) */
    }
  };
  /** Who spoke last (not us): the large picture in the speaker layout. */
  let speaker = '';
  const known = new Map<string, string>();
  const names = new Map<string, string>();

  /** The tile of a participant, made when there is none yet. */
  const personTile = (tile: Tile): TileView => {
    const existing = views.get(tile.sid);
    if (existing) return existing;
    const shown = tileView(tile);
    const { sid } = tile;
    const { root } = shown;
    views.set(sid, shown);
    grid.append(root);
    shown.pin.addEventListener('click', () => togglePin(sid));
    if (tile.self) {
      root.append(selfTools);
      draggable(root, () => stage, (corner) => (selfCorner.value = corner), () => root.classList.contains('floating'));
    } else void setOutput(shown.video, calls.devices.peek().audioOutput);
    return shown;
  };
  /** The state of a participant in words, for the tile's label. */
  const stateOf = (tile: Tile, raised: boolean, isSpeaking: boolean): string[] => {
    const lost = tile.conn === 'lost' || tile.conn === 'reconnecting';
    return [
      raised ? t('call.handRaised') : '',
      !tile.audio ? t('call.micOff') : '',
      !tile.video ? t('call.camOffState') : '',
      tile.muted ? t('call.mutedByModerator') : '',
      tile.conn === 'poor' ? t('call.poor') : lost ? t('call.lost') : '',
      isSpeaking ? t('call.speaking') : '',
    ].filter(Boolean);
  };
  const paintPerson = (tile: Tile, raised: boolean, isSpeaking: boolean) => {
    const shown = personTile(tile);
    play(shown.video, tile.stream);
    // A participant a moderator muted is not played (mesh calls have no
    // server in the media path to enforce it).
    if (!tile.self) shown.video.muted = tile.muted;
    const good = tile.conn === 'ok' || tile.conn === 'connected';
    const { classList } = shown.root;
    classList.toggle('has-video', tile.video && !!tile.stream?.getVideoTracks().some((tr) => tr.readyState === 'live'));
    classList.toggle('self', tile.self);
    classList.toggle('mirrored', tile.self && calls.facing.value !== 'environment');
    classList.toggle('speaking', isSpeaking);
    classList.toggle('poor', !good);
    classList.toggle('raised', raised);
    shown.label.textContent = tile.self ? t('call.you', { nick: tile.nick }) : tile.nick;
    const marks = { hand: raised, micOff: !tile.audio || tile.muted, alert: !good };
    shown.state.replaceChildren(...(['hand', 'micOff', 'alert'] as const).filter((name) => marks[name]).map((name) => icon(name)));
    shown.root.setAttribute('aria-label', [shown.label.textContent, ...stateOf(tile, raised, isSpeaking)].join(', '));
  };
  const screenTile = (tile: Tile): ReturnType<typeof screenView> => {
    const existing = screens.get(tile.sid);
    if (existing) return existing;
    const shown = screenView(tile.self);
    screens.set(tile.sid, shown);
    const key = `screen ${tile.sid}`;
    shown.pin.addEventListener('click', () => togglePin(key));
    if (!tile.self) void setOutput(shown.video, calls.devices.peek().audioOutput);
    return shown;
  };
  const paintScreen = (tile: Tile, stream: MediaStream): HTMLElement => {
    const shown = screenTile(tile);
    const hasSound = !tile.self && (stream.getAudioTracks?.().length ?? 0) > 0;
    shown.sound.hidden = !hasSound;
    shown.moderate(tile.muted);
    shown.state.replaceChildren(...(tile.self && !calls.local.peek().screenAudio ? [h('span', { class: 'tile-hint' }, t('call.screenNoSound'))] : []));
    play(shown.video, stream);
    shown.label.textContent = tile.self ? t('call.screenYours') : t('call.screenOf', { nick: tile.nick });
    shown.root.setAttribute('aria-label', shown.label.textContent);
    return shown.root;
  };
  /** Remove the tiles of `shown` that are not to `stay`. */
  const dropTiles = (shown: Map<string, TileView>, stay: (sid: string) => boolean) => {
    for (const [sid, { root }] of shown) {
      if (stay(sid)) continue;
      root.remove();
      shown.delete(sid);
    }
  };

  // Updated in place, so video elements keep playing.
  scope.effect(() => {
    const tiles = calls.tiles.value;
    const speaking = calls.localSpeaking.value;
    const hands = calls.hands.value;
    dropTiles(views, (sid) => tiles.has(sid));
    for (const tile of tiles.values()) {
      const isSpeaking = tile.audio && (tile.self ? speaking : tile.speaking && !tile.muted);
      if (isSpeaking && !tile.self) speaker = tile.sid;
      paintPerson(tile, hands.has(chat.client.fold(tile.nick)), isSpeaking);
    }
    // Shared screens, ahead of the people.
    dropTiles(screens, (sid) => !!tiles.get(sid)?.screen);
    let at = 0;
    for (const tile of tiles.values()) {
      if (!tile.screen) continue;
      const root = paintScreen(tile, tile.screen);
      // In a stable order, so videos are not moved on every update.
      if (grid.children[at] !== root) grid.insertBefore(root, grid.children[at] ?? null);
      at++;
    }
    arrange(tiles, pinned.value, layout.value, showSelf.value, view.value);
  });

  /** The key of the tile to show large: the pinned one, else a shared
   * screen, else (in the speaker layout and the small window) who speaks. */
  function largeTile(all: ReadonlyMap<string, TileView>, tiles: readonly Tile[], pin: string | null, mode: 'grid' | 'speaker', size: CallView): string | null {
    if (pin !== null && all.has(pin)) return pin;
    const sharedBy = tiles.filter((tile) => tile.screen).sort((a, b) => Number(a.self) - Number(b.self))[0];
    if (sharedBy) return `screen ${sharedBy.sid}`;
    const others = tiles.filter((tile) => !tile.self);
    if (size !== 'mini' && (mode !== 'speaker' || others.length < 2)) return null;
    const talking = others.find((tile) => tile.sid === speaker) ?? others[0];
    return talking?.sid ?? [...views.keys()][0] ?? null;
  }
  /** Make a tile large, or let it float when it is our own; whether it
   * takes a place in the grid. */
  function place(key: string, tile: TileView, focused: boolean, alone: boolean, self: boolean): boolean {
    const { classList, dataset } = tile.root;
    const isSelf = !key.startsWith('screen ') && classList.contains('self');
    const floating = isSelf && !focused && (!alone || stage.classList.contains('waiting'));
    classList.toggle('focused', focused);
    classList.toggle('floating', floating);
    tile.root.hidden = floating && !self;
    if (isSelf) dataset.corner = selfCorner.value;
    return !focused && !floating;
  }
  /** `choice`: whether there is another tile to show large instead. */
  function paintPin(tile: TileView, isPinned: boolean, choice: boolean): void {
    const text = t(isPinned ? 'call.unpin' : 'call.pin', { name: tile.label.textContent ?? '' });
    tile.pin.setAttribute('aria-label', text);
    tile.pin.title = text;
    tile.pin.classList.toggle('on', isPinned);
    tile.pin.hidden = tile.root.classList.contains('floating') || !(isPinned || choice);
  }
  /** Which tile is large, whether our own floats, and how the rest is laid out. */
  function arrange(tiles: ReadonlyMap<string, Tile>, pin: string | null, mode: 'grid' | 'speaker', self: boolean, size: CallView): void {
    const all = new Map<string, TileView>(views);
    for (const [sid, tile] of screens) all.set(`screen ${sid}`, tile);
    const people = [...tiles.values()];
    const alone = people.every((tile) => tile.self);
    const large = largeTile(all, people, pin, mode, size);
    let inGrid = 0;
    for (const [key, tile] of all) {
      if (place(key, tile, key === large, alone, self)) inGrid++;
      // Alone, there is nothing to choose from.
      const choice = all.size > 1 && (large !== null || inGridOf(all) > 1);
      paintPin(tile, key === pin, choice);
    }
    selfTools.hidden = ![...views.values()].some((tile) => tile.root.classList.contains('floating'));
    showSelfButton.hidden = self || alone || size === 'mini';
    showSelfButton.dataset.corner = selfCorner.value;
    stage.classList.toggle('spotlight', large !== null);
    stage.classList.toggle('alone', large !== null && inGrid === 0);
    grid.classList.toggle('sharing', screens.size > 0);
    grid.dataset.count = String(inGrid);
    pipButton.hidden = !document.pictureInPictureEnabled || size === 'mini' || !pipSource();
    fit();
  }
  function inGridOf(all: ReadonlyMap<string, TileView>): number {
    return [...all.values()].filter((tile) => !tile.root.classList.contains('floating')).length;
  }
  function fit(): void {
    const { clientWidth, clientHeight } = stage;
    if (!clientWidth || !clientHeight) return;
    stage.classList.toggle('wide', clientWidth > clientHeight * 1.2);
    // Upright pictures on an upright phone, wide ones else.
    grid.style.setProperty('--columns', String(bestColumns(Number(grid.dataset.count) || 1, clientWidth, clientHeight, 8, clientWidth > clientHeight ? 16 / 9 : 1)));
  }
  if (typeof ResizeObserver !== 'undefined') {
    const resized = new ResizeObserver(fit);
    resized.observe(stage);
    scope.onCleanup(() => resized.disconnect());
  }

  scope.effect(() => {
    const output = calls.devices.value.audioOutput;
    for (const tile of views.values()) if (!tile.root.classList.contains('self')) void setOutput(tile.video, output);
    for (const tile of screens.values()) void setOutput(tile.video, output);
  });

  // Who comes, goes, shares and raises a hand, for screen readers.
  scope.effect(() => {
    const tiles = calls.tiles.value;
    const hands = calls.hands.value;
    const news: string[] = [];
    const seen = new Set<string>();
    for (const tile of tiles.values()) {
      if (tile.self) continue;
      seen.add(tile.sid);
      const state = `${tile.screen ? 's' : ''}${hands.has(chat.client.fold(tile.nick)) ? 'h' : ''}`;
      const before = known.get(tile.sid);
      if (before === undefined) news.push(t('call.personJoined', { nick: tile.nick }));
      if (state.includes('s') && !before?.includes('s')) news.push(t('call.personShares', { nick: tile.nick }));
      if (state.includes('h') && !before?.includes('h')) news.push(t('call.personHand', { nick: tile.nick }));
      known.set(tile.sid, state);
      names.set(tile.sid, tile.nick);
    }
    for (const sid of known.keys()) {
      if (seen.has(sid)) continue;
      known.delete(sid);
      if (call.peek()) news.push(t('call.personLeft', { nick: names.get(sid) ?? '' }));
    }
    if (news.length) spoken.textContent = news.join('. ');
  });

  // Participants and moderation.
  scope.effect(() => {
    const c = call.value;
    const tiles = [...calls.tiles.value.values()];
    const hands = calls.hands.value;
    people.paint('users', t('call.people'), t('call.participants', { count: tiles.length }));
    people.button.dataset.count = String(tiles.length);
    const channel = c?.kind === 'group' ? chat.find(c.peer) : undefined;
    const mine = channel?.members.value.get(chat.client.fold(chat.client.nick.value));
    const level = calls.info.value?.moderateLevel ?? 'op';
    const canModerate = !!mine && (mine.prefix.includes('@') || (level === 'voice' && mine.prefix.includes('+')) || level === 'member');
    endAll.hidden = !canModerate;
    const act = (label: string, cls: string, nick: string, run: () => void) => h('button', { type: 'button', class: cls, 'aria-label': `${label}: ${nick}`, onclick: run }, label);
    peopleList.replaceChildren(
      ...tiles.map((tile) => {
        const flags = [hands.has(chat.client.fold(tile.nick)) ? t('call.handRaised') : '', !tile.audio ? t('call.micOff') : '', !tile.video ? t('call.camOffState') : '', tile.muted ? t('call.mutedByModerator') : '', tile.conn === 'lost' ? t('call.lost') : '']
          .filter(Boolean)
          .join(', ');
        const actions =
          canModerate && !tile.self
            ? h(
                'span',
                { class: 'mod-actions' },
                act(tile.muted ? t('call.modUnmute') : t('call.modMute'), 'link', tile.nick, () => calls.moderate(tile.muted ? 'UNMUTE' : 'MUTE', tile.nick)),
                act(t('call.kick'), 'link danger', tile.nick, () => calls.moderate('KICK', tile.nick)),
                act(t('call.ban'), 'link danger', tile.nick, () => calls.moderate('BAN', tile.nick)),
              )
            : null;
        return h('li', {}, h('span', {}, tile.self ? t('call.you', { nick: tile.nick }) : tile.nick), flags ? h('span', { class: 'muted small' }, ` · ${flags}`) : null, actions);
      }),
    );
  });

  // Keyboard shortcuts while in a call. (By the key's place too: with Alt
  // a Mac types a special character.)
  const shortcuts: Record<string, () => void> = {
    m: () => void calls.toggleAudio(),
    v: () => void calls.toggleVideo(),
    s: () => void (calls.screenAvailable() && calls.toggleScreen()),
    h: () => calls.toggleHand(),
    f: () => void (canFullscreen && toggleFullscreen()),
    p: () => void (call.peek()?.kind === 'group' && (showPeople.value = !showPeople.peek())),
  };
  const onKey = (e: KeyboardEvent) => {
    if (!calls.call.peek() || !e.altKey || e.ctrlKey || e.metaKey || e.shiftKey || e.repeat) return;
    const act = shortcuts[e.key.toLowerCase()] ?? (/^[a-z]$/i.test(e.key) ? undefined : shortcuts[e.code.replace('Key', '').toLowerCase()]);
    if (!act) return;
    e.preventDefault();
    act();
  };
  document.addEventListener('keydown', onKey);
  scope.onCleanup(() => document.removeEventListener('keydown', onKey));

  // Outcomes and problems as toasts.
  scope.effect(() => {
    const ended = calls.ended.value;
    if (ended) chat.toast(tr(`call.ended.${ended.reason}`, { peer: ended.peer }), ['hangup', 'left', 'empty', 'answered-elsewhere', 'rejected-elsewhere', 'moved', 'replaced'].includes(ended.reason) ? 'info' : 'error');
  });
  scope.effect(() => {
    const problem = calls.problem.value;
    if (problem) {
      chat.toast(tr(`call.errors.${problem}`, {}, 'call.errors.media'), ['unmutedByModerator', 'alreadyActive', 'microphoneSwitched', 'cameraSwitched'].includes(problem) ? 'info' : 'error');
      calls.problem.value = null;
    }
  });
  return panel;
}

/** The incoming-call privacy setting for the settings dialog. */
export function privacyField(calls: CallManager): HTMLElement | null {
  if (!calls.available()) return null;
  const select = h('select', { id: 'set-call-privacy' });
  for (const [value, label] of [
    ['all', t('call.privacyAll')],
    ['accounts', t('call.privacyAccounts')],
    ['channels', t('call.privacyChannels')],
    ['none', t('call.privacyNone')],
  ] as const) {
    select.append(h('option', { value, selected: calls.privacy.peek() === value }, label));
  }
  select.addEventListener('change', () => calls.setPrivacy(select.value as Privacy));
  return h('div', { class: 'field' }, h('label', { for: 'set-call-privacy' }, t('call.privacy')), select);
}
