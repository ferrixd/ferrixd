# Web Client Architecture

How the first-party web client in
[`web/`](https://github.com/ferrixd/ferrixd/tree/main/web) is built, where
things live, and how to add to it. For what it offers its users, see
[Web Client & Admin](/guide/web-client).

The client is TypeScript on [bQuery](https://bquery.js.org), bundled by Vite
to static files. It has no server part of its own: the browser speaks IRC to
ferrixd over a WebSocket, and everything the client knows arrives as IRC
lines or from `/config.json`.

## Layers

Each layer knows only the ones below it.

```text
 main.ts            start-up, login, which screen is shown
   │
 ui/                views: functions that build DOM and keep it current
   │
 state.ts, calls/   the model: conversations, messages, calls — in signals
   │
 irc/               the protocol: lines, capabilities, login, sending
   │
 WebSocket          ferrixd's [web] listener
```

| Path | What it does |
| --- | --- |
| `src/main.ts` | entry point: reads `/config.json`, logs in, builds `IrcClient`, `Chat` and `CallManager`, shows the login screen or the chat |
| `src/irc/` | `message.ts` parses and serializes lines, `client.ts` is the connection, `sasl.ts` the logins, `split.ts` cuts long texts |
| `src/state.ts` | `Chat` with its `Buffer`s: the conversations |
| `src/history.ts`, `src/moderation.ts`, `src/ignore.ts`, `src/account.ts` | parts of the model: what older lines and playback change, modes and bans, the ignore list, the `ACCOUNT` commands |
| `src/calls/` | `manager.ts` runs calls; `peer.ts` one WebRTC connection, `sfu.ts` the LiveKit session, `media.ts` devices, `platform.ts` wake lock and media keys, `e2ee.ts` keys and frame encryption |
| `src/e2ee/`, `src/encryption.ts` | [encrypted messages](/internals/message-encryption): `engine.ts` decides whom to encrypt to and keeps the groups, `mls.ts` wraps the MLS library, `identity.ts` keys and codes, `wire.ts` the formats, `directory.ts` the `KEYS` command, `store.ts` the browser's database. Loaded only where the server offers it. `encryption.ts` connects it with the conversations |
| `src/ui/` | the views; `dom.ts` has the building blocks |
| `src/i18n.ts` | every text, in English and German |
| `src/styles.css` | the design tokens (first part) and all styles |
| `src/admin/`, `src/view.ts` | the admin dashboard and the viewer for encrypted files: separate pages that share little with the chat |
| `public/` | copied as it is: service worker, manifest, icons |
| `test/`, `e2e/` | unit tests (Vitest, happy-dom) and browser tests (Playwright) |

## bQuery

bQuery is a small library of modules. The client uses few of them:

| Module | Used for |
| --- | --- |
| `reactive` | `signal`, `computed`, `effect`, `batch`: all state. `persistedSignal` for settings kept in the browser |
| `core` | `$(el).on(…)`, behind `h()` |
| `i18n` | `createI18n`, behind `t()` |
| `a11y` | focus trapping in the settings, and `auditA11y` in the unit tests |
| `media` | media queries as signals |

There are no bQuery components, router or templates here. A signal holds a
value, `.value` reads it, and an effect runs again when a signal it read
changes:

```ts
const count = signal(0);
effect(() => console.log(count.value)); // 0
count.value++; // 1
```

`.peek()` reads without subscribing. Use it in event handlers, and in an
effect for whatever should not trigger it.

## State

`Chat` (`state.ts`) is created with the connection and holds a `Buffer` for
the server, each channel and each direct conversation. What a view shows is a
signal: `chat.buffers`, `chat.active`, `buffer.lines`, `buffer.members`,
`buffer.unread` and so on.

- **Values in signals are replaced, not changed.** `buffer.lines.value =
  [...]` updates the views; pushing to the old array does not.
- **`buffer.lines` is a window** of at most 1,000 lines on the conversation. It
  moves through the history in both directions; `buffer.newer` holds
  what arrived while it does not reach the newest message, and is `null`
  otherwise.
- **Messages have a stable `key`** (the server's message ID, or a local one),
  which the message list uses to keep its rows.
- **Only the model changes the model.** Views call methods (`chat.say`,
  `chat.join`, `chat.react`), and the change comes back through the signals,
  usually once the server has answered.
- **What outlives a page** is in the browser's storage: settings through
  `persistedSignal`, the channels to rejoin and a remembered login in
  `localStorage`, unsent drafts per tab in `sessionStorage` (`drafts.ts`).

## The IRC layer

`IrcClient` (`irc/client.ts`) owns the socket. It negotiates capabilities,
logs in, reconnects with backoff, and paces what is sent so that the server's
flood protection never triggers.

- `client.send('JOIN', ['#rust'])` queues a line; it returns `false` without
  a connection.
- `client.request(…)` sends a labelled line and resolves with the server's
  complete answer (`labeled-response`). It resolves with an empty list when
  no answer came: after 15 seconds, without a connection, or on a server
  without `labeled-response`.
- `client.onMessage(…)` and `client.onBatch(…)` deliver parsed messages.
  `Chat.handle` and `CallManager.handle` are two such listeners.
- `client.has('draft/chathistory')` says whether a capability was
  negotiated. A feature that needs one checks it and hides itself otherwise.

A message on its way in, end to end:

```text
socket → parse() → IrcClient (login, batches, labels)
       → Chat.handle() → buffer.add() → buffer.lines (signal)
       → the message list's effect → changed rows only
```

## Views, scopes and events

A view is a function that takes a `Scope` and returns an element:

```ts
export function memberCount(scope: Scope, buffer: Buffer): HTMLElement {
  const label = h('span');
  scope.text(label, () => `${t('chat.members')}: ${buffer.members.value.size}`);
  return label;
}
```

- **`h(tag, attributes, …children)`** creates an element. Strings become text
  nodes, never HTML, so nothing a user writes can inject markup.
  `on…` attributes are event listeners.
- **`Scope`** collects effects and cleanups. Whoever creates a scope disposes
  it when the view goes away. An effect made without a scope leaks.
- **Elements are created once** and updated in place by effects. Lists with
  state worth keeping (focus, a playing video, a scroll position) are
  reconciled: see `reconcile` in `ui/messages.ts` and the tiles in
  `ui/call.ts`.
- **Events** are DOM events and method calls. There is no event bus. Something
  one part asks of another goes through a signal on the model
  (`buffer.jump`, for example, makes the message list scroll to a message).
- **Dialogs** use `openSheet` (`ui/dialog.ts`), a native `<dialog>` with a
  scope of its own. Filtered lists use `optionList` (`ui/listbox.ts`).

### Calls

`CallManager` exposes the call as signals (`call`, `tiles`, `local`,
`hands`, `problem`) and takes its media, peers and SFU session as
dependencies, so the unit tests run it with stand-ins (`fakeCalls` in
`test/helpers.ts`). Its views are `ui/call-preview.ts` (before a call),
`ui/call-ringing.ts` (incoming), `ui/call.ts` (the panel and its controls)
and `ui/call-stage.ts` (tiles and layout). The wire format is in
[Calls & E2EE](/guide/calls-e2ee#calls).

## Working on it

You need Node 24 and a ferrixd with `[web]` on `https://localhost:8443`
([minimal configuration](/guide/web-client#serving-the-web-client)).

```sh
cd web
npm ci
npm run dev        # live reload; /irc, /upload, … go to the local ferrixd
```

It keeps running. In another terminal:

```sh
cd web
npm run typecheck
npm test           # unit tests; npx vitest watches
npm run build      # → web/dist
```

The browser tests need a built client and a server binary:

```sh
cargo build --release -p ferrixd
cd web && npm run build
npx playwright install chromium   # once; or firefox, webkit
npm run e2e -- --project=chromium
```

Each worker starts a ferrixd of its own with a fresh database, so nothing has
to run beforehand. `npm run e2e -- chat.spec.ts --headed` shows the browser.
After a failure, `test-results/` has a screenshot and a trace
(`npx playwright show-trace <file>`).

Two measurements are scripts rather than tests, because their results depend
on the machine: `npm run measure` (size, start-up, rendering) and
`npm run media` ([calls over bad networks](/reference/media-quality)).

### Conventions

- **Texts** go into `i18n.ts`, in both languages. The German text must have
  the same shape as the English one, or the type check fails.
- **Colours** are tokens (`var(--…)`), defined for light and dark.
  `test/contrast.test.ts` checks the pairs in use against WCAG AA; add new
  pairs there.
- **Accessibility** is part of a feature: a name for every control, a way to
  do it from the keyboard, focus that goes somewhere sensible afterwards.
  [What the client promises](/guide/accessibility).
- **Tests**: a model or view test in `test/`, and a browser test in `e2e/`
  when real layout, focus, storage or media matter.

## Example: a feature from end to end

Suppose channels should be markable as favourites, shown first in the
sidebar.

**1. The model.** A favourite belongs to the conversation and stays in this
browser, so it is a persisted signal next to the others in `state.ts`:

```ts
const favourites = persistedSignal<string[]>('ferrix.favourites', []);

// in class Chat
isFavourite(buffer: Buffer): boolean {
  return favourites.value.includes(this.key(buffer.name.value));
}

toggleFavourite(buffer: Buffer): void {
  const key = this.key(buffer.name.peek());
  const now = favourites.peek();
  // A new array: changing the old one would not update any view.
  favourites.value = now.includes(key) ? now.filter((k) => k !== key) : [...now, key];
}
```

**2. The texts**, in both languages in `i18n.ts`:

```ts
chat: { favourite: 'Mark as favourite', unfavourite: 'Remove from favourites' }
```

**3. The view.** A button for the channel header. It reads the signal inside
an effect, so it follows changes made anywhere:

```ts
export function favouriteButton(scope: Scope, chat: Chat, buffer: Buffer): HTMLElement {
  const button = h('button', { type: 'button', class: 'icon-button', onclick: () => chat.toggleFavourite(buffer) });
  scope.effect(() => {
    const on = chat.isFavourite(buffer);
    button.replaceChildren(icon('thumbtack'));
    button.classList.toggle('active', on);
    const label = t(on ? 'chat.unfavourite' : 'chat.favourite');
    button.setAttribute('aria-label', label);
    button.title = label;
  });
  return button;
}
```

**4. The test**, in `test/`:

```ts
it('marks a channel as a favourite', () => {
  const { chat } = fakeChat();
  const scope = new Scope();
  const buffer = chat.buffer('#rust', 'channel');
  const button = favouriteButton(scope, chat, buffer);
  button.click();
  expect(chat.isFavourite(buffer)).toBe(true);
  expect(button.getAttribute('aria-label')).toBe('Remove from favourites');
  scope.dispose();
});
```

**5. The sidebar.** In its existing effect in `ui/app.ts`, sort the buffers by
`chat.isFavourite(buffer)` *before* the check that nothing changed (it compares
the order with what is shown). The effect then runs again whenever a favourite
changes, and redraws only when the order did. Finish
with the user documentation and a changelog entry.

If a feature needs the server, start in the IRC layer instead: check the
capability with `client.has(…)`, send with `client.send(…)`, and handle the
answer in `Chat.handle`.
