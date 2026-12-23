import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { Devices } from '../src/calls/media';
import { parse } from '../src/irc/message';
import { callPanel } from '../src/ui/call';
import { previewDialog } from '../src/ui/call-preview';
import { bestColumns, nearestCorner } from '../src/ui/call-stage';
import { Scope } from '../src/ui/dom';
import { fakeCalls, fakeStream } from './helpers';

const flush = () => new Promise((resolve) => setTimeout(resolve, 0));
const one = (sid: string, nick: string, video = true) => `{"nick":"${nick}","sid":"${sid}","audio":true,"video":${video},"muted":false,"conn":"ok"}`;
const joined = (...others: string[]) =>
  `:srv CALL JOINED g1 #c :{"channel":"#c","media":"video","mode":"mesh","self":${one('me~1', 'me')},"participants":[${others.join(',')}],"ice":{"iceServers":[]}}`;

/** Tracks that can end by themselves, as a device that is unplugged does. */
function endable(audio: boolean, video: boolean): MediaStream {
  const stream = fakeStream(audio, video);
  for (const track of stream.getTracks()) {
    const target = new EventTarget();
    track.addEventListener = target.addEventListener.bind(target) as typeof track.addEventListener;
    (track as unknown as { lose(): void }).lose = () => {
      (track as unknown as { readyState: string }).readyState = 'ended';
      target.dispatchEvent(new Event('ended'));
    };
  }
  return stream;
}
const lose = (track: MediaStreamTrack | undefined) => (track as unknown as { lose(): void }).lose();

describe('call layout', () => {
  it('fits the tiles into the space there is', () => {
    expect(bestColumns(1, 800, 600)).toBe(1);
    expect(bestColumns(2, 1200, 400)).toBe(2);
    expect(bestColumns(2, 390, 700, 8, 1)).toBe(1);
    expect(bestColumns(4, 1200, 700)).toBe(2);
    expect(bestColumns(9, 1200, 700)).toBe(3);
  });

  it('snaps to the nearest corner', () => {
    expect(nearestCorner(10, 10, 100, 100)).toBe('top-left');
    expect(nearestCorner(90, 60, 100, 100)).toBe('bottom-right');
  });
});

describe('microphone meter', () => {
  afterEach(() => {
    document.querySelectorAll('dialog').forEach((d) => d.remove());
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  /** What the preview says after `seconds` of a silent microphone. */
  async function silent(state: AudioContextState, seconds: number): Promise<string | null | undefined> {
    vi.useFakeTimers();
    vi.stubGlobal('AudioContext', class {
      state = state;
      resume = () => Promise.resolve();
      close = () => Promise.resolve();
      createMediaStreamSource = () => ({ connect: () => undefined });
      createAnalyser = () => ({ fftSize: 0, getByteTimeDomainData: (data: Uint8Array) => data.fill(128) });
    });
    vi.stubGlobal('RTCPeerConnection', class {});
    vi.spyOn(HTMLMediaElement.prototype, 'srcObject', 'set').mockImplementation(() => undefined);
    vi.stubGlobal('isSecureContext', true);
    vi.stubGlobal('navigator', Object.assign(Object.create(navigator), {
      mediaDevices: { getUserMedia: () => Promise.resolve(fakeStream(true, false)), enumerateDevices: () => Promise.resolve([]), addEventListener: () => undefined, removeEventListener: () => undefined },
    }));
    previewDialog(fakeCalls().calls, { kind: 'start', target: '#c', video: false });
    await vi.advanceTimersByTimeAsync(seconds * 1000);
    expect(document.querySelector('dialog [role=alert]')?.textContent ?? '').toBe('');
    expect(document.querySelector<HTMLElement>('.mic-level')?.hidden).toBe(false);
    return document.querySelector('.mic-level [role=status]')?.textContent;
  }

  it('says when nothing is heard', async () => {
    expect(await silent('running', 5)).toBe('');
    document.querySelectorAll('dialog').forEach((d) => d.remove());
    expect(await silent('running', 7)).toMatch(/^Nothing to hear yet/);
  });

  it('does not blame the microphone when the browser cannot measure', async () => {
    expect(await silent('suspended', 20)).toBe('');
  });
});

describe('call panel', () => {
  let scope: Scope;
  beforeEach(() => {
    scope = new Scope();
    localStorage.clear();
    vi.stubGlobal('MediaStream', function () {
      return endable(false, false);
    });
  });
  afterEach(() => {
    scope.dispose();
    document.body.replaceChildren();
    vi.unstubAllGlobals();
  });

  async function inCall(overrides: Parameters<typeof fakeCalls>[1] = {}) {
    const all = fakeCalls('me', { capture: async (a, v) => endable(a, v), ...overrides });
    const panel = callPanel(scope, all.calls, all.chat);
    document.body.append(panel);
    all.feed(':me!u@h JOIN #c');
    await all.calls.joinGroup('#c', true);
    all.feed(joined(one('alice~2', 'alice'), one('bob~3', 'bob')));
    await flush();
    const button = (name: string) => [...panel.querySelectorAll<HTMLButtonElement>('button')].find((b) => b.getAttribute('aria-label') === name);
    return { ...all, panel, button };
  }

  it('shows someone large when pinned, and everyone again after', async () => {
    const { panel, button } = await inCall();
    expect(panel.querySelector('.tile.focused')).toBeNull();
    expect(panel.querySelectorAll('.tile.floating')).toHaveLength(1);
    button('Show alice large')!.click();
    expect(panel.querySelector('.tile.focused .tile-name')?.textContent).toBe('alice');
    button('Stop showing alice large')!.click();
    expect(panel.querySelector('.tile.focused')).toBeNull();
  });

  it('hides and moves one\'s own picture', async () => {
    const { panel, button } = await inCall();
    const self = panel.querySelector<HTMLElement>('.tile.self')!;
    const before = self.dataset.corner;
    button('Move your picture to the next corner')!.click();
    expect(self.dataset.corner).not.toBe(before);
    button('Hide your picture')!.click();
    expect(self.hidden).toBe(true);
    const back = panel.querySelector<HTMLButtonElement>('.show-self')!;
    expect(document.activeElement).toBe(back);
    back.click();
    expect(self.hidden).toBe(false);
  });

  it('raises a hand, tells newcomers, and shows the hands of others', async () => {
    const { panel, button, feed, sent, calls } = await inCall();
    button('Raise your hand')!.click();
    const hand = (line: string | undefined) => line && parse(line)!;
    const raised = hand(sent.at(-1));
    expect(raised).toMatchObject({ command: 'TAGMSG', params: ['#c'], tags: { '+ferrix.chat/call-hand': 'raised', '+ferrix.chat/call-id': 'g1' } });
    feed(':srv CALL PARTICIPANT g1 cleo JOIN audio=on,video=off,muted=no,conn=ok,sid=cleo~4');
    expect(hand(sent.at(-1))).toMatchObject({ params: ['cleo'], tags: { '+ferrix.chat/call-hand': 'raised' } });

    feed('@+ferrix.chat/call-hand=raised;+ferrix.chat/call-id=g1 :alice!u@h TAGMSG #c');
    expect(calls.hands.peek().has('alice')).toBe(true);
    expect(panel.querySelector('[role="status"].sr-only')?.textContent).toContain('alice raised a hand');
    // Of another call, or of someone who is not in this one: not shown.
    feed('@+ferrix.chat/call-hand=raised;+ferrix.chat/call-id=other :bob!u@h TAGMSG #c', '@+ferrix.chat/call-hand=raised;+ferrix.chat/call-id=g1 :mallory!u@h TAGMSG #c');
    expect([...calls.hands.peek()].sort()).toEqual(['alice', 'me']);
    // Also after a change of nick.
    feed(':alice!u@h NICK alicia');
    expect([...calls.hands.peek()].sort()).toEqual(['alicia', 'me']);
    feed(':alicia!u@h NICK alice');
    feed(':srv CALL PARTICIPANT g1 alice LEAVE reason=left,sid=alice~2');
    expect(calls.hands.peek().has('alice')).toBe(false);
  });

  it('answers the call shortcuts, also where Alt types a special character', async () => {
    const { calls, panel } = await inCall();
    const press = (key: string, code: string) => document.dispatchEvent(new KeyboardEvent('keydown', { key, code, altKey: true, cancelable: true }));
    press('m', 'KeyM');
    await flush();
    expect(calls.local.peek().audio).toBe(false);
    press('µ', 'KeyM');
    await flush();
    expect(calls.local.peek().audio).toBe(true);
    press('p', 'KeyP');
    expect(panel.querySelector<HTMLElement>('.call-people-panel')!.hidden).toBe(false);
  });

  it('asks before ending the call for everyone', async () => {
    const { panel, feed, sent } = await inCall();
    feed(':srv 353 me = #c :@me alice bob', ':srv 366 me #c :End');
    const ask = vi.fn(() => false);
    vi.stubGlobal('confirm', ask);
    const end = [...panel.querySelectorAll<HTMLButtonElement>('button')].find((b) => b.textContent === 'End for everyone')!;
    end.click();
    expect(ask).toHaveBeenCalled();
    expect(sent.some((l) => l.startsWith('CALL END'))).toBe(false);
  });

  it('makes room when another conversation is opened', async () => {
    const { chat, panel, button } = await inCall();
    button('Hide the messages')!.click();
    expect(panel.classList.contains('full')).toBe(true);
    chat.active.value = 'alice';
    expect(panel.classList.contains('full')).toBe(false);
  });

  it('goes on with another microphone when one is unplugged', async () => {
    const { calls, chat } = await inCall();
    const first = calls.local.peek().stream!.getAudioTracks()[0];
    lose(first);
    await flush();
    await flush();
    const now = calls.local.peek().stream!.getAudioTracks().find((x) => x.readyState === 'live');
    expect(now).toBeDefined();
    expect(now).not.toBe(first);
    expect(chat.toasts.peek().at(-1)?.text).toContain('Another one is used now');
  });

  it('keeps a mute that came while the other microphone opened', async () => {
    let release: (() => void) | undefined;
    let wait = false;
    const { calls } = await inCall({
      capture: async (a, v) => {
        if (wait) await new Promise<void>((resolve) => (release = resolve));
        return endable(a, v);
      },
    });
    wait = true;
    lose(calls.local.peek().stream!.getAudioTracks()[0]);
    await flush();
    await calls.toggleAudio();
    expect(calls.local.peek().audio).toBe(false);
    release!();
    await flush();
    await flush();
    expect(calls.local.peek().audio).toBe(false);
    expect(calls.local.peek().stream!.getAudioTracks().find((x) => x.readyState === 'live')?.enabled).toBe(false);
  });

  it.each(['flip', 'loss', 'switch'])('keeps the camera off that was turned off during a %s', async (how) => {
    let release: (() => void) | undefined;
    let wait = false;
    let late: MediaStream | undefined;
    const { calls } = await inCall({
      capture: async (a, v) => {
        if (!wait) return endable(a, v);
        await new Promise<void>((resolve) => (release = resolve));
        return (late = endable(a, v));
      },
    });
    wait = true;
    const live = calls.local.peek().stream!.getVideoTracks()[0];
    if (how === 'flip') void calls.flipCamera();
    else if (how === 'loss') lose(live);
    else void calls.useDevice('videoInput', 'other');
    await flush();
    const first = release!;
    await calls.toggleVideo();
    expect(release).toBe(first);
    expect(calls.local.peek().video).toBe(false);
    first();
    await flush();
    await flush();
    expect(calls.local.peek().video).toBe(false);
    expect(calls.local.peek().stream!.getVideoTracks()).toHaveLength(0);
    expect(late!.getVideoTracks()[0]!.readyState).toBe('ended');
    // And on again when asked.
    wait = false;
    await calls.toggleVideo();
    expect(calls.local.peek().video).toBe(true);
  });

  it('lowers the hand of whoever left while the connection was gone', async () => {
    const { calls, feed } = await inCall();
    for (const nick of ['alice', 'bob']) feed(`@+ferrix.chat/call-hand=raised;+ferrix.chat/call-id=g1 :${nick}!u@h TAGMSG #c`);
    expect([...calls.hands.peek()].sort()).toEqual(['alice', 'bob']);
    feed(joined(one('bob~3', 'bob')));
    await flush();
    expect([...calls.hands.peek()]).toEqual(['bob']);
  });

  it('goes back to the other camera when the new one cannot be sent', async () => {
    const { calls, peers, sent } = await inCall();
    const before = calls.facing.peek();
    const states = () => sent.filter((l) => l.startsWith('CALL STATE'));
    expect(peers.length).toBeGreaterThan(0);
    let failures = 1;
    for (const peer of peers) Object.defineProperty(peer, 'gate', { get: () => (failures-- > 0 ? Promise.reject(new Error('no')) : undefined) });
    await calls.flipCamera();
    expect(calls.facing.peek()).toBe(before);
    expect(calls.local.peek().video).toBe(true);
    expect(calls.local.peek().stream!.getVideoTracks().filter((x) => x.readyState === 'live')).toHaveLength(1);
    // Lost, and no replacement can be sent: the others are told.
    failures = 1;
    const told = states().length;
    lose(calls.local.peek().stream!.getVideoTracks()[0]);
    await flush();
    await flush();
    expect(calls.local.peek().video).toBe(false);
    expect([...calls.tiles.peek().values()].find((x) => x.self)?.video).toBe(false);
    expect(states().length).toBeGreaterThan(told);
  });

  it('opens the camera once when it is turned on twice', async () => {
    const waiting: (() => void)[] = [];
    const opened: MediaStream[] = [];
    let wait = false;
    const { calls } = await inCall({
      capture: async (a, v) => {
        if (wait) await new Promise<void>((resolve) => waiting.push(resolve));
        const stream = endable(a, v);
        opened.push(stream);
        return stream;
      },
    });
    await calls.toggleVideo();
    opened.length = 0;
    wait = true;
    const both = [calls.toggleVideo(), calls.toggleVideo()];
    await flush();
    // The later one is there first.
    for (const release of waiting.reverse()) {
      release();
      await flush();
    }
    await Promise.all(both);
    const live = calls.local.peek().stream!.getVideoTracks();
    expect(live).toEqual(opened[0]!.getVideoTracks());
    expect(live[0]!.readyState).toBe('live');
    expect(opened[1]!.getVideoTracks()[0]!.readyState).toBe('ended');
  });

  it('keeps hands with their seats when names were passed on', async () => {
    const { calls, feed } = await inCall();
    feed(joined(one('bob~3', 'bob'), one('alice~2', 'alice')));
    feed('@+ferrix.chat/call-hand=raised;+ferrix.chat/call-id=g1 :bob!u@h TAGMSG #c');
    feed(joined(one('bob~3', 'alice'), one('alice~2', 'carol')));
    await flush();
    expect([...calls.hands.peek()]).toEqual(['alice']);
  });

  it('leaves the camera of the next call alone when a flip ends late', async () => {
    let release: (() => void) | undefined;
    let wait = false;
    const { calls, feed } = await inCall({
      capture: async (a, v) => {
        if (wait) await new Promise<void>((resolve) => (release = resolve));
        return endable(a, v);
      },
    });
    wait = true;
    const flip = calls.flipCamera();
    await flush();
    calls.hangup();
    wait = false;
    const next = calls.joinGroup('g1', false);
    await flush();
    feed(joined().replace('"media":"video"', '"media":"audio"'));
    await next;
    release!();
    await flip;
    await flush();
    expect(calls.call.peek()).not.toBeNull();
    expect(calls.local.peek().stream?.getVideoTracks() ?? []).toHaveLength(0);
    expect(calls.facing.peek()).toBeNull();
  });

  it('keeps the Tab stop on a control the small view shows', async () => {
    const { panel, button } = await inCall();
    const stops = () => [...panel.querySelectorAll<HTMLElement>('.call-controls button')].filter((b) => b.tabIndex === 0);
    button('Raise your hand')!.dispatchEvent(new FocusEvent('focusin', { bubbles: true }));
    for (const b of panel.querySelectorAll<HTMLElement>('.call-controls button')) b.tabIndex = b.matches('.ctl-hand') ? 0 : -1;
    button('Minimise call')!.click();
    expect(panel.classList.contains('minimized')).toBe(true);
    expect(stops()).toHaveLength(1);
    expect(stops()[0]!.matches('.ctl-hand')).toBe(false);
  });

  it('says so when no other microphone is there', async () => {
    let gone = false;
    const { calls, chat } = await inCall({ capture: async (a, v) => (gone ? Promise.reject(new Error('none')) : endable(a, v)) });
    gone = true;
    lose(calls.local.peek().stream!.getAudioTracks()[0]);
    await flush();
    await flush();
    expect(calls.local.peek().audio).toBe(false);
    expect(calls.call.peek()).not.toBeNull();
    expect(chat.toasts.peek().at(-1)?.kind).toBe('error');
  });

  it('switches between front and rear camera, one open at a time', async () => {
    const asked: unknown[] = [];
    const open: MediaStreamTrack[] = [];
    let most = 0;
    const { calls } = await inCall({
      capture: async (a, v, choice) => {
        const stream = endable(a, v);
        open.push(...stream.getVideoTracks());
        most = Math.max(most, open.filter((x) => x.readyState === 'live').length);
        if (v) asked.push(choice?.facing);
        return stream;
      },
    });
    await calls.flipCamera();
    expect(asked.at(-1)).toBe('environment');
    expect(most).toBe(1);
    await calls.flipCamera();
    expect(asked.at(-1)).toBe('user');
    calls.hangup();
    expect(calls.facing.peek()).toBeNull();
  });

  it('looks for a new path after a network change', async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      const all = fakeCalls();
      let restarts = 0;
      all.feed(':srv CALL ICE :{"iceServers":[],"ttl":600}');
      await all.calls.startDirect('bob', false);
      const links = (all.calls as unknown as { peers: Map<string, { restart(): void }> }).peers;
      for (const link of links.values()) link.restart = () => restarts++;
      window.dispatchEvent(new Event('online'));
      window.dispatchEvent(new Event('online'));
      vi.advanceTimersByTime(600);
      expect(restarts).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it('follows the devices that are plugged in', async () => {
    const devices: Devices = { audioInput: [], videoInput: [], audioOutput: [] };
    const { calls } = fakeCalls('me', { listDevices: async () => ({ ...devices, audioInput: [{ deviceId: 'a', label: 'Headset' } as MediaDeviceInfo] }) });
    await calls.refreshDevices();
    expect(calls.present.peek().audioInput[0]?.label).toBe('Headset');
  });
});
