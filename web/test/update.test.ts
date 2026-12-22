import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { buildOf, pageBusy, updatePrompt, UpdateWatcher } from '../src/update';

const OLD = 'aaaaaaaaaaaa';
const NEW = 'bbbbbbbbbbbb';
const page = (id: string) => `<html><head><meta name="ferrix-build" content="${id}" /></head></html>`;

const prompt = () => document.querySelector('.update-prompt');
const button = (n: number) => document.querySelectorAll<HTMLButtonElement>('.update-prompt button')[n]!;

beforeEach(() => {
  vi.useFakeTimers();
  document.body.replaceChildren();
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

function serve(...answers: Array<string | Error | Response>) {
  const fetch = vi.fn(async () => {
    const answer = answers.length > 1 ? answers.shift()! : answers[0]!;
    if (answer instanceof Error) throw answer;
    return typeof answer === 'string' ? new Response(answer) : answer;
  });
  vi.stubGlobal('fetch', fetch);
  return fetch;
}

describe('build detection', () => {
  it('reads only a stamped ID', () => {
    expect(buildOf(page(OLD))).toBe(OLD);
    expect(buildOf(page('__FERRIX_BUILD__'))).toBeNull();
    expect(buildOf('<html>another page</html>')).toBeNull();
  });

  it('reports another build, and asks the server itself, not a cache', async () => {
    const fetch = serve(page(OLD), page(NEW));
    const watcher = new UpdateWatcher(OLD);
    await watcher.check();
    expect(watcher.available.value).toBe(false);
    expect(fetch).toHaveBeenCalledWith('/', expect.objectContaining({ cache: 'no-store' }));
    vi.advanceTimersByTime(61_000);
    await watcher.check();
    expect(watcher.available.value).toBe(true);
  });

  it.each([
    ['offline', new Error('offline')],
    ['a server error', new Response(page(NEW), { status: 503 })],
    ['a foreign page', '<html>maintenance</html>'],
  ])('%s is no update', async (_, answer) => {
    serve(answer);
    const watcher = new UpdateWatcher(OLD);
    await watcher.check();
    expect(watcher.available.value).toBe(false);
  });

  it('asks at most once a minute, and never in a development build', async () => {
    const fetch = serve(page(OLD));
    const watcher = new UpdateWatcher(OLD);
    await watcher.check();
    await watcher.check();
    expect(fetch).toHaveBeenCalledTimes(1);
    await new UpdateWatcher(null).check();
    expect(fetch).toHaveBeenCalledTimes(1);
  });
});

describe('update prompt', () => {
  const available = () => {
    const watcher = new UpdateWatcher(OLD);
    watcher.available.value = true;
    return watcher;
  };

  it('appears without taking the focus and reloads only on request', () => {
    const field = document.createElement('textarea');
    document.body.append(field);
    field.focus();
    const reload = vi.fn();
    updatePrompt(available(), () => false, reload);
    vi.advanceTimersByTime(15_000);
    expect(prompt()).not.toBeNull();
    expect(document.activeElement).toBe(field);
    expect(reload).not.toHaveBeenCalled();
    button(0).click();
    expect(reload).toHaveBeenCalledOnce();
  });

  it('waits for the end of a call or of a composition, and steps aside for a new one', () => {
    let busy = true;
    const reload = vi.fn();
    updatePrompt(available(), () => busy, reload);
    vi.advanceTimersByTime(60 * 60_000);
    expect(prompt()).toBeNull();
    busy = false;
    vi.advanceTimersByTime(5_000);
    expect(prompt()).toBeNull();
    vi.advanceTimersByTime(10_000);
    expect(prompt()).not.toBeNull();
    // Busy again just before the click: no reload.
    busy = true;
    button(0).click();
    expect(reload).not.toHaveBeenCalled();
    expect(prompt()).toBeNull();
  });

  it('stays away for hours after "Later"', () => {
    updatePrompt(available(), () => false, vi.fn());
    vi.advanceTimersByTime(15_000);
    button(1).click();
    vi.advanceTimersByTime(3 * 60 * 60_000);
    expect(prompt()).toBeNull();
    vi.advanceTimersByTime(61 * 60_000);
    expect(prompt()).not.toBeNull();
  });

  it('counts text, dialogs and recordings as busy, an empty composer not', () => {
    const field = document.createElement('textarea');
    document.body.append(field);
    field.focus();
    expect(pageBusy()).toBe(false);
    field.value = 'half a mess';
    expect(pageBusy()).toBe(true);
    field.value = '';
    // Every composer holds a reply banner, hidden until a reply is chosen.
    const reply = document.createElement('div');
    reply.className = 'reply-banner';
    reply.hidden = true;
    document.body.append(reply);
    expect(pageBusy()).toBe(false);
    reply.hidden = false;
    expect(pageBusy()).toBe(true);
    reply.remove();
    const bar = document.createElement('div');
    bar.className = 'recording-bar';
    document.body.append(bar);
    expect(pageBusy()).toBe(true);
    bar.remove();
    const dialog = document.createElement('dialog');
    dialog.setAttribute('open', '');
    document.body.append(dialog);
    expect(pageBusy()).toBe(true);
  });
});
