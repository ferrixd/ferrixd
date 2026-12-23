/**
 * What the system around a running call should know: keep the screen on,
 * route audio as a call, and show the call (with its controls) where the
 * system shows media. Everything here is optional and missing in some
 * browsers; a call works without it.
 */

interface AudioSession {
  type: string;
}

export interface CallActions {
  hangup: () => void;
  toggleMicrophone: () => void;
  toggleCamera: () => void;
}

export class CallPlatform {
  private lock: WakeLockSentinel | null = null;
  private active = false;
  /** A lock is asked for already. */
  private asking = false;
  private readonly visible = () => {
    // The system takes the lock back whenever the page is hidden.
    if (document.visibilityState === 'visible') void this.keepAwake();
  };

  /** A call began (or goes on, with another title). */
  start(title: string, actions: CallActions): void {
    const session = navigator.mediaSession as MediaSession | undefined;
    if (session && typeof MediaMetadata !== 'undefined') session.metadata = new MediaMetadata({ title });
    if (this.active) return;
    this.active = true;
    // iOS: without this a call may play on the ringer's volume, or stop
    // other audio only when the microphone opens.
    const audio = (navigator as Navigator & { audioSession?: AudioSession }).audioSession;
    if (audio) audio.type = 'play-and-record';
    for (const [name, run] of [
      ['hangup', actions.hangup],
      ['togglemicrophone', actions.toggleMicrophone],
      ['togglecamera', actions.toggleCamera],
    ] as const) this.action(name, run);
    document.addEventListener('visibilitychange', this.visible);
    void this.keepAwake();
  }

  /** Tell the system what is on, for its own mute and camera buttons. */
  state(microphone: boolean, camera: boolean): void {
    const session = navigator.mediaSession as (MediaSession & { setMicrophoneActive?: (on: boolean) => Promise<void>; setCameraActive?: (on: boolean) => Promise<void> }) | undefined;
    if (!this.active || !session) return;
    void session.setMicrophoneActive?.(microphone)?.catch(() => undefined);
    void session.setCameraActive?.(camera)?.catch(() => undefined);
  }

  stop(): void {
    if (!this.active) return;
    this.active = false;
    document.removeEventListener('visibilitychange', this.visible);
    void this.lock?.release().catch(() => undefined);
    this.lock = null;
    for (const name of ['hangup', 'togglemicrophone', 'togglecamera'] as const) this.action(name, null);
    const session = navigator.mediaSession as MediaSession | undefined;
    if (session) session.metadata = null;
    const audio = (navigator as Navigator & { audioSession?: AudioSession }).audioSession;
    if (audio) audio.type = 'auto';
  }

  private action(name: string, run: (() => void) | null): void {
    try {
      (navigator.mediaSession as MediaSession | undefined)?.setActionHandler(name as MediaSessionAction, run);
    } catch {
      // An action this browser does not know.
    }
  }

  private async keepAwake(): Promise<void> {
    if (!this.active || this.asking || (this.lock && !this.lock.released)) return;
    this.asking = true;
    const lock = await (navigator.wakeLock as WakeLock | undefined)?.request('screen').catch(() => null);
    this.asking = false;
    if (!lock) return;
    // The call ended while the lock was asked for.
    if (!this.active) void lock.release().catch(() => undefined);
    else this.lock = lock;
  }
}
