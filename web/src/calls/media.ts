/**
 * Local media: capture with understandable errors, device lists, output
 * device selection and a speaking detector. Camera and microphone are only
 * ever opened by an explicit user action (the caller of {@link capture}).
 */

export type MediaErrorKind = 'permission' | 'noDevice' | 'busy' | 'insecure' | 'unsupported' | 'media';

export class MediaError extends Error {
  constructor(
    readonly kind: MediaErrorKind,
    message: string,
  ) {
    super(message);
  }
}

export interface DeviceChoice {
  audioInput?: string | undefined;
  videoInput?: string | undefined;
  audioOutput?: string | undefined;
  /** The front or the rear camera (a phone's), instead of a certain one. */
  facing?: Facing | undefined;
}

export type Facing = 'user' | 'environment';

export interface Devices {
  audioInput: MediaDeviceInfo[];
  videoInput: MediaDeviceInfo[];
  audioOutput: MediaDeviceInfo[];
}

export function mediaSupported(): boolean {
  return typeof navigator !== 'undefined' && !!navigator.mediaDevices?.getUserMedia && typeof RTCPeerConnection !== 'undefined';
}

/** Whether audio output can be routed (`HTMLMediaElement.setSinkId`). */
export function canChooseOutput(): boolean {
  return typeof HTMLMediaElement !== 'undefined' && 'setSinkId' in HTMLMediaElement.prototype;
}

/** Map a getUserMedia failure to something a person can act on. */
export function mediaError(err: unknown): MediaError {
  const name = (err as { name?: string } | null)?.name ?? '';
  const message = (err as { message?: string } | null)?.message ?? String(err);
  switch (name) {
    case 'NotAllowedError':
    case 'PermissionDeniedError':
    case 'SecurityError':
      return new MediaError('permission', message);
    case 'NotFoundError':
    case 'DevicesNotFoundError':
    case 'OverconstrainedError':
      return new MediaError('noDevice', message);
    case 'NotReadableError':
    case 'TrackStartError':
    case 'AbortError':
      return new MediaError('busy', message);
    default:
      return new MediaError('media', message);
  }
}

/** getUserMedia constraints for the chosen devices. */
function constraints(audio: boolean, video: boolean, choice: DeviceChoice): MediaStreamConstraints {
  return {
    audio: audio
      ? { echoCancellation: true, noiseSuppression: true, autoGainControl: true, ...(choice.audioInput ? { deviceId: { exact: choice.audioInput } } : {}) }
      : false,
    video: video
      ? { width: { ideal: 1280 }, height: { ideal: 720 }, frameRate: { ideal: 30 }, ...(choice.facing ? { facingMode: { ideal: choice.facing } } : choice.videoInput ? { deviceId: { exact: choice.videoInput } } : {}) }
      : false,
  };
}

const overconstrained = (err: unknown): boolean => (err as { name?: string }).name === 'OverconstrainedError';

/** Open microphone and/or camera. */
export async function capture(audio: boolean, video: boolean, choice: DeviceChoice = {}): Promise<MediaStream> {
  if (typeof window !== 'undefined' && !window.isSecureContext) throw new MediaError('insecure', 'insecure context');
  if (!mediaSupported()) throw new MediaError('unsupported', 'WebRTC is not supported');
  try {
    return await navigator.mediaDevices.getUserMedia(constraints(audio, video, choice));
  } catch (err) {
    if (!overconstrained(err)) throw mediaError(err);
    // A remembered device that is gone: fall back to the default for that
    // one input only — first the camera (keeping the chosen microphone),
    // then the microphone (keeping the chosen camera). If neither alone
    // helps, report the error instead of silently switching both.
    const attempts: DeviceChoice[] = [];
    if (video && choice.videoInput) attempts.push({ audioInput: choice.audioInput });
    if (audio && choice.audioInput) attempts.push({ videoInput: choice.videoInput });
    for (const attempt of attempts) {
      try {
        return await navigator.mediaDevices.getUserMedia(constraints(audio, video, attempt));
      } catch (retry) {
        if (!overconstrained(retry)) throw mediaError(retry);
      }
    }
    throw mediaError(err);
  }
}

export async function listDevices(): Promise<Devices> {
  const empty: Devices = { audioInput: [], videoInput: [], audioOutput: [] };
  if (!navigator.mediaDevices?.enumerateDevices) return empty;
  const all = await navigator.mediaDevices.enumerateDevices();
  return {
    audioInput: all.filter((d) => d.kind === 'audioinput'),
    videoInput: all.filter((d) => d.kind === 'videoinput'),
    audioOutput: all.filter((d) => d.kind === 'audiooutput'),
  };
}

/** The cameras are a phone's or tablet's front and rear ones. */
export function hasRearCamera(devices: Devices): boolean {
  return devices.videoInput.length > 1 && (devices.videoInput.some((d) => /\b(back|rear|environment|rück)/i.test(d.label)) || matchMedia('(pointer: coarse)').matches);
}

/** Route an element's audio to a device, where supported. */
export async function setOutput(el: HTMLMediaElement, deviceId: string | undefined): Promise<void> {
  const sink = el as HTMLMediaElement & { setSinkId?: (id: string) => Promise<void> };
  if (!sink.setSinkId) return;
  try {
    await sink.setSinkId(deviceId ?? '');
  } catch {
    /* the device vanished: keep the current output */
  }
}

export function stopStream(stream: MediaStream | null | undefined): void {
  for (const track of stream?.getTracks() ?? []) track.stop();
}

/**
 * Calls `onChange(speaking)` as the audio level of a stream crosses a
 * threshold (with a short hold, so speech pauses do not flicker).
 */
export class SpeakingDetector {
  private ctx: AudioContext | null = null;
  private timer: ReturnType<typeof setInterval> | undefined;
  private speaking = false;
  private quietSince = 0;

  constructor(
    stream: MediaStream,
    private readonly onChange: (speaking: boolean) => void,
    /** Each measured level, 0 to 1 (for a meter). Never called while the
     * browser does not run audio (Firefox without any sound output). */
    onLevel?: (level: number) => void,
  ) {
    const Ctx = (globalThis as { AudioContext?: typeof AudioContext }).AudioContext;
    if (!Ctx || !stream.getAudioTracks().length) return;
    try {
      const ctx = (this.ctx = new Ctx());
      if (ctx.state === 'suspended') void ctx.resume().catch(() => undefined);
      const source = ctx.createMediaStreamSource(stream);
      const analyser = ctx.createAnalyser();
      analyser.fftSize = 512;
      source.connect(analyser);
      const data = new Uint8Array(analyser.fftSize);
      this.timer = setInterval(() => {
        // Nothing is measured yet: that is not silence.
        if (ctx.state !== 'running') return;
        analyser.getByteTimeDomainData(data);
        let sum = 0;
        for (const v of data) sum += ((v - 128) / 128) ** 2;
        const level = Math.sqrt(sum / data.length);
        const now = Date.now();
        onLevel?.(Math.min(1, level * 4));
        if (level > 0.04) {
          this.quietSince = now;
          if (!this.speaking) this.set(true);
        } else if (this.speaking && now - this.quietSince > 600) {
          this.set(false);
        }
      }, 120);
    } catch {
      this.stop();
    }
  }

  private set(speaking: boolean): void {
    this.speaking = speaking;
    this.onChange(speaking);
  }

  stop(): void {
    clearInterval(this.timer);
    void this.ctx?.close().catch(() => undefined);
    this.ctx = null;
  }
}
