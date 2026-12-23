/**
 * Before a call: the preview (camera picture, microphone level, devices,
 * encryption) that every call we place or join starts with, and the device
 * choices, which the running call and the settings use too.
 */

import { signal } from '@bquery/bquery/reactive';

import type { CallManager } from '../calls/manager';
import { MediaError, SpeakingDetector, canChooseOutput, capture, hasRearCamera, mediaSupported, stopStream } from '../calls/media';
import { t } from '../i18n';
import { openSheet } from './dialog';
import { Scope, h, icon } from './dom';

export type PreviewTarget =
  | { kind: 'direct'; target: string; video: boolean }
  | { kind: 'start'; target: string; video: boolean }
  | { kind: 'join'; target: string; label: string; video: boolean };

/** The preview before calling, starting or joining: camera preview, device
 * choice, microphone/camera switches. Media is only opened here, by the
 * user's click that opened the dialog. */
export function previewDialog(calls: CallManager, target: PreviewTarget): void {
  const scope = new Scope();
  // Beside the button that opened it, once closed (unless the call began).
  const opener = document.activeElement;
  const dialog = h('dialog', { class: 'sheet call-preview', 'aria-labelledby': 'call-preview-title' });
  const withVideo = signal(target.video);
  const withAudio = signal(true);
  const preview = h('video', { autoplay: true, playsinline: true, class: 'preview-video', 'aria-hidden': 'true' });
  preview.muted = true;
  const placeholder = h('div', { class: 'preview-off' }, t('call.noPreview'));
  const error = h('p', { class: 'error', role: 'alert' });
  const retry = h('button', { type: 'button', class: 'link', hidden: true, onclick: () => {
    // Asked for again as the user first wanted it.
    withAudio.value = true;
    withVideo.value = target.video;
    void refresh();
  } }, t('chat.tryAgain'));
  // The microphone at work: a bar that moves with one's voice.
  const bar = h('span', { class: 'mic-level-bar' });
  const heard = h('span', { class: 'muted small', role: 'status' });
  const meter = h('div', { class: 'mic-level', hidden: true }, icon('mic'), h('span', { class: 'mic-level-track', 'aria-hidden': 'true' }, bar), heard);
  let detector: SpeakingDetector | null = null;
  let silence: ReturnType<typeof setTimeout> | undefined;
  const listen = (to: MediaStream | null) => {
    detector?.stop();
    clearTimeout(silence);
    detector = null;
    meter.hidden = !to?.getAudioTracks().length;
    heard.textContent = '';
    if (meter.hidden || !to) return;
    const spoke = () => {
      clearTimeout(silence);
      heard.textContent = t('call.micHeard');
    };
    // Silence counts from the first measurement: without one, nobody knows
    // whether the microphone works, and it is not to blame.
    let measured = false;
    detector = new SpeakingDetector(to, (on) => on && spoke(), (level) => {
      if (!measured) silence = setTimeout(() => (heard.textContent = t('call.micSilent')), 6000);
      measured = true;
      bar.style.setProperty('--level', level.toFixed(2));
    });
  };
  let stream: MediaStream | null = null;
  let handedOver = false;
  let closed = false;
  // Each refresh supersedes the one before: a capture that resolves after a
  // newer refresh started, or after the dialog closed, is stopped at once.
  let generation = 0;

  const mediaMessage = (err: unknown) => t(`call.errors.${err instanceof MediaError ? err.kind : 'media'}`);
  const refresh = async () => {
    const mine = ++generation;
    stopStream(stream);
    stream = null;
    listen(null);
    preview.srcObject = null;
    error.textContent = '';
    retry.hidden = true;
    const audio = withAudio.peek();
    const video = withVideo.peek();
    if (closed || (!video && !audio)) return;
    // As asked, then each device alone: a refused microphone need not cost
    // the camera, nor a refused camera the microphone.
    const attempts: [boolean, boolean][] = audio && video ? [[true, true], [true, false], [false, true]] : [[audio, video]];
    let failure: unknown;
    for (const [a, v] of attempts) {
      let captured: MediaStream;
      try {
        captured = await capture(a, v, { ...calls.devices.peek(), ...(calls.facing.peek() ? { facing: calls.facing.peek()! } : {}) });
      } catch (err) {
        if (closed || mine !== generation) return;
        failure ??= err;
        continue;
      }
      if (closed || mine !== generation) {
        stopStream(captured);
        return;
      }
      stream = captured;
      preview.srcObject = stream;
      listen(stream);
      if (failure !== undefined) {
        withAudio.value = a;
        withVideo.value = v;
        error.textContent = mediaMessage(failure);
        retry.hidden = false;
      }
      await calls.refreshDevices();
      return;
    }
    // Nothing to capture: the call goes ahead listening only, and is not
    // asked for again (the browser would only refuse once more).
    withAudio.value = false;
    withVideo.value = false;
    error.textContent = `${mediaMessage(failure)} ${t('call.listenOnly')}`;
    retry.hidden = false;
  };

  const selects = deviceSelects(scope, calls, async (kind) => {
    if (kind !== 'audioOutput') await refresh();
  });
  const flip = h('button', { type: 'button', class: 'icon-button preview-flip', 'aria-label': t('call.flip'), title: t('call.flip'), onclick: () => {
    void calls.flipCamera().then(refresh);
  } }, icon('flip'));
  // Starting a channel call: encrypt it end to end (when the server leaves
  // the choice to us and this browser can).
  const e2eeToggle = h('input', { type: 'checkbox', id: 'pv-e2ee', checked: calls.preferE2ee.peek() });
  e2eeToggle.addEventListener('change', () => (calls.preferE2ee.value = e2eeToggle.checked));
  const e2eeField =
    target.kind === 'start' && calls.e2eeAvailable() && calls.info.peek()?.e2ee !== 'required'
      ? h('div', { class: 'field inline' }, e2eeToggle, h('label', { for: 'pv-e2ee' }, t('call.e2eeStart')))
      : null;
  const camToggle = h('input', { type: 'checkbox', id: 'pv-cam', checked: target.video });
  const micToggle = h('input', { type: 'checkbox', id: 'pv-mic', checked: true });
  camToggle.addEventListener('change', () => {
    withVideo.value = camToggle.checked;
    void refresh();
  });
  micToggle.addEventListener('change', () => {
    withAudio.value = micToggle.checked;
    void refresh();
  });
  scope.effect(() => {
    micToggle.checked = withAudio.value;
  });
  scope.effect(() => {
    const on = withVideo.value;
    camToggle.checked = on;
    preview.hidden = !on;
    flip.hidden = !on || !hasRearCamera(calls.present.value);
    preview.classList.toggle('mirrored', calls.facing.value !== 'environment');
    placeholder.hidden = on;
  });

  const heading =
    target.kind === 'direct' ? t('call.previewCall', { peer: target.target }) : target.kind === 'start' ? t('call.startChannel') : t('call.previewHeading');
  const go = h('button', { type: 'submit', class: 'primary' }, target.kind === 'join' ? t('call.previewJoin') : target.kind === 'start' ? t('call.previewStart') : t('call.previewCall', { peer: target.target }));
  const form = h(
    'form',
    {
      method: 'dialog',
      class: 'card',
      onsubmit: (e: Event) => {
        e.preventDefault();
        handedOver = true;
        calls.adoptStream(stream, withAudio.peek(), withVideo.peek());
        const video = withVideo.peek();
        dialog.close();
        if (target.kind === 'direct') void calls.startDirect(target.target, video);
        else if (target.kind === 'start') void calls.startGroup(target.target, video);
        else void calls.joinGroup(target.target, video);
      },
    },
    h('h2', { id: 'call-preview-title' }, heading),
    target.kind === 'join' ? h('p', { class: 'muted' }, target.label) : null,
    h('div', { class: 'preview-frame' }, preview, placeholder, flip),
    error,
    retry,
    h('div', { class: 'field inline' }, micToggle, h('label', { for: 'pv-mic' }, t('call.withMicrophone'))),
    meter,
    h('div', { class: 'field inline' }, camToggle, h('label', { for: 'pv-cam' }, t('call.withCamera'))),
    h('details', { class: 'preview-devices' }, h('summary', {}, t('call.devices')), ...selects.fields),
    e2eeField,
    h('p', { class: 'muted small' }, t(calls.e2eeAvailable() ? 'call.encryption' : 'call.encryptionTransport')),
    h('div', { class: 'row end' }, h('button', { type: 'button', onclick: () => dialog.close() }, t('chat.cancel')), go),
  );
  dialog.append(form);
  document.body.append(dialog);
  dialog.addEventListener('close', () => {
    closed = true;
    listen(null);
    scope.dispose();
    if (!handedOver) stopStream(stream);
    dialog.remove();
    if (!handedOver && opener instanceof HTMLElement && opener.isConnected) opener.focus();
  });
  dialog.showModal();
  go.focus();
  // Start at the top (the focus trap may have scrolled to a later control).
  form.scrollTop = 0;
  if (!mediaSupported()) {
    error.textContent = t('call.errors.unsupported');
    go.disabled = true;
    return;
  }
  void refresh();
}

type DeviceKind = 'audioInput' | 'videoInput' | 'audioOutput';

/** Choices of microphone, camera and speaker, following what is plugged in.
 * `changed` applies a choice (before or during a call). */
export function deviceSelects(scope: Scope, calls: CallManager, changed: (kind: DeviceKind, id: string) => void | Promise<void>, prefix = 'dev'): { fields: HTMLElement[] } {
  const field = (kind: DeviceKind, id: string, label: string) => {
    const select = h('select', { id });
    select.addEventListener('change', () => {
      calls.devices.value = { ...calls.devices.peek(), [kind]: select.value || undefined };
      if (kind === 'videoInput') calls.facing.value = null;
      void changed(kind, select.value);
    });
    scope.effect(() => {
      const list = calls.present.value[kind].filter((d) => d.deviceId && d.deviceId !== 'default');
      const chosen = calls.devices.value[kind];
      const gone = chosen && list.length > 0 && !list.some((d) => d.deviceId === chosen);
      select.replaceChildren(
        h('option', { value: '' }, t('call.defaultDevice')),
        ...list.map((d, i) => h('option', { value: d.deviceId, selected: d.deviceId === chosen }, d.label || `${label} ${i + 1}`)),
        // The remembered device is not here: calls use the default.
        ...(gone ? [h('option', { value: chosen, selected: true }, t('call.deviceGone'))] : []),
      );
    });
    return h('div', { class: 'field' }, h('label', { for: id }, label), select);
  };
  const fields = [field('audioInput', `${prefix}-audio`, t('call.microphone')), field('videoInput', `${prefix}-video`, t('call.camera'))];
  if (canChooseOutput()) fields.push(field('audioOutput', `${prefix}-output`, t('call.speaker')));
  void calls.refreshDevices();
  return { fields };
}

/** Switch devices during a call. */
export function devicesDialog(calls: CallManager, owner: Scope): void {
  openSheet(
    t('call.devices'),
    'devices',
    ({ scope }) => [...deviceSelects(scope, calls, (kind, id) => calls.useDevice(kind, id)).fields, canChooseOutput() ? null : h('p', { class: 'muted small' }, t('call.outputBySystem'))],
    owner,
  );
}
