// ferrix web client service worker: an offline app shell. Hashed build
// assets are cached on first use (they never change); the HTML shell is
// network-first with a cached fallback; everything else (the IRC socket,
// uploads, /config.json, the admin API) is never touched.
//
// It also shows Web Push notifications (draft/webpush): each push carries
// one IRC line (a direct message or a mention), already decrypted by the
// browser (RFC 8291).
//
// The build stamps its ID here, so every release has a different sw.js (which
// is how a browser notices it) and a cache of its own.
const CACHE = 'ferrix-shell-__FERRIX_BUILD__';
const SHELL = ['/', '/manifest.webmanifest', '/icon.svg', '/icon-192.png', '/badge-96.png'];

// Remembers which build was active last; the order of the caches does not
// tell (a rollback uses an old one again, and an installation can fail).
const RECORD = 'ferrix-active';

self.addEventListener('install', (event) => {
  event.waitUntil(caches.open(CACHE).then((c) => c.addAll(SHELL)).then(() => self.skipWaiting()));
});

/** Delete the caches of old builds, except the one that was active until now:
 * tabs that still run it may load parts of it that the server no longer has.
 * Caches of anything else on this origin are not ours. */
async function dropOldCaches() {
  const others = (await caches.keys()).filter((k) => k.startsWith('ferrix-shell-') && k !== CACHE);
  const record = await caches.open(RECORD);
  const last = await (await record.match('/'))?.text();
  await record.put('/', new Response(CACHE));
  // Without a record (builds before 1.13 kept none) any of them may be the
  // one in use: the next build deletes them.
  if (last === undefined) return;
  await Promise.all(others.filter((k) => k !== last).map((k) => caches.delete(k)));
}

self.addEventListener('activate', (event) => {
  event.waitUntil(dropOldCaches().then(() => self.clients.claim()));
});

self.addEventListener('fetch', (event) => {
  const request = event.request;
  if (request.method !== 'GET') return;
  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;
  if (url.pathname.startsWith('/assets/')) {
    event.respondWith(
      caches.match(request).then(
        (hit) =>
          hit ||
          fetch(request).then((response) => {
            if (response.ok) {
              const copy = response.clone();
              caches.open(CACHE).then((c) => c.put(request, copy));
            }
            return response;
          }),
      ),
    );
    return;
  }
  // Opening an uploaded file in a tab is a navigation too: leave those alone.
  if (url.pathname.startsWith('/files/') || url.pathname === '/upload') return;
  if (request.mode === 'navigate') {
    event.respondWith(
      fetch(request)
        .then((response) => {
          // Only a successful HTML page may become the offline shell.
          if (response.ok && (response.headers.get('Content-Type') ?? '').startsWith('text/html')) {
            const copy = response.clone();
            caches.open(CACHE).then((c) => c.put('/', copy));
          }
          return response;
        })
        .catch(() => caches.open(CACHE).then((c) => c.match('/'))),
    );
  }
});

// --- Web Push -------------------------------------------------------------

// IRC formatting codes (bold, colour, reset, ...) are dropped from previews.
const FORMATTING = /\x03(\d{1,2}(,\d{1,2})?)?|\x04[0-9a-fA-F]{0,6}(,[0-9a-fA-F]{6})?|[\x02\x0f\x11\x16\x1d\x1e\x1f]/g;

/** What the server puts in the place of an encrypted message's text. */
const SEALED = '[Encrypted message: this client cannot show it]';

/** The first word of `rest` and what follows it, or null if nothing does. */
function cutWord(rest) {
  const space = rest.indexOf(' ');
  return space === -1 ? null : [rest.slice(0, space), rest.slice(space + 1).trimStart()];
}

/** Who wrote what to whom in one IRC line, or null if it is no PRIVMSG. */
function privmsgOf(line) {
  let rest = line.replace(/[\r\n]+$/, '');
  if (rest.startsWith('@')) rest = rest.slice(rest.indexOf(' ') + 1).trimStart();
  let source = '';
  if (rest.startsWith(':')) {
    const cut = cutWord(rest);
    if (!cut) return null;
    [source, rest] = cut;
  }
  const [command, params] = cutWord(rest) ?? [''];
  if (command.toUpperCase() !== 'PRIVMSG') return null;
  const [target, text] = cutWord(params) ?? [];
  if (text === undefined) return null;
  return { nick: source.slice(1).split('!')[0].split('@')[0], target, text: text.startsWith(':') ? text.slice(1) : text };
}

/** What a notification says of a message. */
function plainText(nick, text) {
  const action = text.startsWith('\x01ACTION ');
  const plain = (action ? `* ${nick} ${text.slice(8).replace(/\x01$/, '')}` : text).replace(FORMATTING, '').trim();
  // Only the open app has the keys: the text is the server's stand-in. (The
  // tag with the ciphertext is mostly too long for a push.)
  if (plain !== SEALED) return plain;
  return /^de\b/i.test(self.navigator?.language ?? '') ? 'Verschlüsselte Nachricht' : 'Encrypted message';
}

/** A notification ({title, body, tag, target}) for one pushed IRC line, or
 * null for anything that is not a PRIVMSG. */
function pushNotification(line) {
  const message = privmsgOf(String(line));
  if (!message) return null;
  const { nick, target } = message;
  const text = plainText(nick, message.text);
  if (!nick || !text) return null;
  const channel = /^[#&+!]/.test(target);
  const buffer = channel ? target : nick;
  return {
    title: channel ? `${nick} \u00b7 ${target}` : nick,
    body: text.length > 200 ? `${text.slice(0, 199)}\u2026` : text,
    tag: buffer.toLowerCase(),
    target: buffer,
  };
}

/** Whether a window client shows the chat (not an uploaded file's viewer
 * or the admin dashboard). */
function isChat(client) {
  const url = new URL(client.url);
  return url.origin === self.location.origin && (url.pathname === '/' || url.pathname === '/index.html');
}

self.addEventListener('push', (event) => {
  const line = event.data ? event.data.text() : '';
  const note = pushNotification(line);
  if (!note) return;
  event.waitUntil(
    self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then((windows) => {
      // The open app shows its own notification; don't double up.
      if (windows.some((w) => isChat(w) && w.visibilityState === 'visible' && w.focused)) return undefined;
      return self.registration.showNotification(note.title, {
        body: note.body,
        tag: note.tag,
        icon: '/icon-192.png',
        // Only its shape is shown (Android's status bar).
        badge: '/badge-96.png',
        data: { target: note.target },
      });
    }),
  );
});

/** How long an open chat has to confirm it took a clicked target. */
const OPEN_ACK_MS = 1500;

/** Send `target` to an open chat; resolves whether the page confirmed it
 * (a page still loading, or of an older build, does not). */
function sendTarget(app, target) {
  return new Promise((resolve) => {
    const channel = new MessageChannel();
    const done = (ok) => {
      clearTimeout(timer);
      channel.port1.close();
      resolve(ok);
    };
    const timer = setTimeout(() => done(false), OPEN_ACK_MS);
    channel.port1.onmessage = () => done(true);
    try {
      app.postMessage({ type: 'ferrix-open', target }, [channel.port2]);
    } catch {
      done(false);
    }
  });
}

self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  const target = (event.notification.data && event.notification.data.target) || '';
  // A new tab (or a reloaded one) learns the conversation from its address.
  const url = target ? `/#open=${encodeURIComponent(target)}` : '/';
  event.waitUntil(
    self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then(async (windows) => {
      const app = windows.find(isChat);
      if (!app) return self.clients.openWindow(url);
      const focused = app.focus().catch(() => undefined);
      if (!target || (await sendTarget(app, target))) return focused;
      // Unconfirmed: load the chat with the target in its address.
      if (typeof app.navigate === 'function') {
        const navigated = await app.navigate(url).catch(() => null);
        if (navigated) return navigated;
      }
      return self.clients.openWindow(url);
    }),
  );
});
