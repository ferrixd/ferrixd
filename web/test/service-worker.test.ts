import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { FALLBACK_TEXT, MESSAGE_TAG } from '../src/e2ee/wire';

const origin = 'https://chat.example.org';
const source = readFileSync(resolve(__dirname, '../public/sw.js'), 'utf8');

function loadWorker(windows: Array<{ url: string; focused?: boolean; visibilityState?: string; postMessage?: unknown; focus?: unknown }>, build = '__FERRIX_BUILD__') {
  const listeners = new Map<string, (event: unknown) => void>();
  const showNotification = vi.fn(async () => undefined);
  const openWindow = vi.fn(async () => undefined);
  const worker = {
    location: { origin },
    skipWaiting: vi.fn(async () => undefined),
    addEventListener: (type: string, listener: (event: unknown) => void) => listeners.set(type, listener),
    clients: { matchAll: vi.fn(async () => windows), openWindow, claim: vi.fn(async () => undefined) },
    registration: { showNotification },
  };
  new Function('self', source.replace('__FERRIX_BUILD__', build))(worker);

  return {
    showNotification,
    openWindow,
    async dispatch(type: string, event: object) {
      const pending: Promise<unknown>[] = [];
      listeners.get(type)!({ ...event, waitUntil: (work: Promise<unknown>) => pending.push(work) });
      await Promise.all(pending);
    },
  };
}

function windowClient(path: string, focused = true, acks = true) {
  return {
    url: new URL(path, origin).href,
    focused,
    visibilityState: 'visible',
    // A loaded chat confirms the target on the port it was sent.
    postMessage: vi.fn((_: unknown, ports?: MessagePort[]) => {
      if (acks) ports?.[0]?.postMessage('ok');
    }),
    focus: vi.fn(async () => undefined),
    navigate: vi.fn(async () => ({})),
  };
}

describe('service worker notification routing', () => {
  it.each([
    ['focused chat', '/', true, false],
    ['unfocused chat', '/index.html', false, true],
    ['focused viewer', '/files/id/encrypted', true, true],
    ['focused admin', '/admin.html', true, true],
  ] as const)('%s: shows a notification only when the chat cannot show it', async (_, path, focused, shows) => {
    const worker = loadWorker([windowClient(path, focused)]);

    await worker.dispatch('push', { data: { text: () => ':Bob!b@host PRIVMSG #Room :hello' } });

    if (shows) {
      expect(worker.showNotification).toHaveBeenCalledExactlyOnceWith('Bob · #Room', expect.objectContaining({
        body: 'hello',
        tag: '#room',
        data: { target: '#Room' },
      }));
    } else {
      expect(worker.showNotification).not.toHaveBeenCalled();
    }
  });

  it.each(['', `@${MESSAGE_TAG}=1:AAEAAg;msgid=x `])('says no more of an encrypted message than that it is one (%s)', async (tags) => {
    const worker = loadWorker([]);
    await worker.dispatch('push', { data: { text: () => `${tags}:Bob!b@host PRIVMSG me :${FALLBACK_TEXT}` } });
    expect(worker.showNotification).toHaveBeenCalledExactlyOnceWith('Bob', expect.objectContaining({ body: 'Encrypted message', data: { target: 'Bob' } }));
  });

  it('focuses an existing chat and sends it the selected conversation', async () => {
    const viewer = windowClient('/files/id/encrypted');
    const chat = windowClient('/index.html', false);
    const worker = loadWorker([viewer, chat]);
    const close = vi.fn();

    await worker.dispatch('notificationclick', { notification: { close, data: { target: '#Room' } } });

    expect(close).toHaveBeenCalledTimes(1);
    expect(chat.postMessage).toHaveBeenCalledExactlyOnceWith({ type: 'ferrix-open', target: '#Room' }, [expect.anything()]);
    expect(chat.focus).toHaveBeenCalledTimes(1);
    expect(chat.navigate).not.toHaveBeenCalled();
    expect(viewer.postMessage).not.toHaveBeenCalled();
    expect(worker.openWindow).not.toHaveBeenCalled();
  });

  it('reloads the chat with the target when the page does not confirm it', async () => {
    const chat = windowClient('/', false, false);
    const worker = loadWorker([chat]);

    await worker.dispatch('notificationclick', { notification: { close: vi.fn(), data: { target: '#Room' } } });

    expect(chat.navigate).toHaveBeenCalledExactlyOnceWith('/#open=%23Room');
    expect(worker.openWindow).not.toHaveBeenCalled();
  });

  it.each([
    [{ target: '#Room&friends' }, '/#open=%23Room%26friends'],
    [undefined, '/'],
  ])('opens a new chat window when no chat is open (%j)', async (data, url) => {
    const worker = loadWorker([windowClient('/admin.html')]);

    await worker.dispatch('notificationclick', { notification: { close: vi.fn(), data } });

    expect(worker.openWindow).toHaveBeenCalledExactlyOnceWith(url);
  });
});

describe('service worker file navigation', () => {
  it.each(['/files/id/encrypted', '/upload'])('leaves %s out of the offline shell', async (path) => {
    const worker = loadWorker([]);
    const respondWith = vi.fn();
    const request = new Request(new URL(path, origin));
    Object.defineProperty(request, 'mode', { value: 'navigate' });

    await worker.dispatch('fetch', { request, respondWith });

    expect(respondWith).not.toHaveBeenCalled();
  });
});

describe('service worker caches', () => {
  afterEach(() => vi.unstubAllGlobals());

  /** A cache storage, and a way to deploy build `id` to it. */
  function browser(...existing: string[]) {
    const stores = new Map<string, Map<string, Response>>(existing.map((name) => [name, new Map()]));
    let offline = false;
    vi.stubGlobal('caches', {
      keys: async () => [...stores.keys()],
      delete: async (name: string) => stores.delete(name),
      open: async (name: string) => {
        if (!stores.has(name)) stores.set(name, new Map());
        const store = stores.get(name)!;
        return {
          match: async (key: string) => store.get(key)?.clone(),
          put: async (key: string, value: Response) => void store.set(key, value),
          addAll: async (keys: string[]) => {
            if (offline) throw new TypeError('Failed to fetch');
            for (const key of keys) store.set(key, new Response(name));
          },
        };
      },
    });
    return {
      stores,
      builds: () => [...stores.keys()].filter((name) => name.startsWith('ferrix-shell-')).map((name) => name.slice(13)).sort(),
      async deploy(id: string, fails = false) {
        const worker = loadWorker([], id);
        offline = fails;
        if (fails) return expect(worker.dispatch('install', {})).rejects.toThrow();
        await worker.dispatch('install', {});
        await worker.dispatch('activate', {});
      },
    };
  }

  it('keep the previous build for tabs that still run it, and drop older ones', async () => {
    const { deploy, builds, stores } = browser('another-app', 'ferrix-shell-v2', 'newer-app');
    await deploy('a');
    expect(builds()).toEqual(['a', 'v2']);
    await deploy('b');
    expect(builds()).toEqual(['a', 'b']);
    expect(stores.has('another-app') && stores.has('newer-app')).toBe(true);
  });

  it('keep the cache of a build without a record when the first upgrade failed', async () => {
    const { deploy, builds } = browser('ferrix-shell-v2');
    await deploy('a', true);
    await deploy('b');
    expect(builds()).toEqual(['a', 'b', 'v2']);
    await deploy('c');
    expect(builds()).toEqual(['b', 'c']);
  });

  it('keep the build a rollback returned to', async () => {
    const { deploy, builds } = browser();
    for (const id of ['a', 'b', 'a', 'c']) await deploy(id);
    expect(builds()).toEqual(['a', 'c']);
  });

  it('keep the active build when the installation of a rollback failed', async () => {
    const { deploy, builds, stores } = browser();
    await deploy('a');
    await deploy('b');
    stores.get('ferrix-shell-a')!.set('/assets/part.js', new Response('part'));
    await deploy('a', true);
    expect(stores.get('ferrix-shell-a')!.has('/assets/part.js')).toBe(true);
    await deploy('c');
    expect(builds()).toEqual(['b', 'c']);
  });
});
