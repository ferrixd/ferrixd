# Browser Compatibility

Which browsers and systems the [web client](/guide/web-client) works in, what
each of them can and cannot do, and how we know. IRC clients are in
[Client Compatibility](/reference/client-compatibility).

## Requirements

| Browser | Oldest version |
| --- | --- |
| Chrome, Edge and other Chromium browsers | 111 |
| Firefox | 121 |
| Safari on macOS, and every browser on iPhone and iPad | 16.4 |

These follow from what the client's code uses (`color-mix()`, `:has()`, ES2022
and `<dialog>`). Older versions may show the page wrongly or not at all.

The server must be reached over **HTTPS** (or `localhost`). Browsers offer
microphone, camera, passkeys, notifications, encryption and installing only
there.

## How it was checked

Each entry in the matrix says where it comes from:

- **T, tested**: automated browser tests of this release drive it in that
  engine, against a real server
  ([`web/e2e`](https://github.com/ferrixd/ferrixd/tree/main/web/e2e), in CI on
  every push).
- **E, engine tested**: tested in the same engine, but on a desktop with a
  phone's screen size, touch and user agent. Not on a phone.
- **D, documented**: not tested by us. The browser's documentation says the
  interface exists
  ([MDN browser data](https://github.com/mdn/browser-compat-data) 8.1.14,
  December 2026), and the client uses it if it finds it.

::: warning No physical devices
No release has been tested systematically on a real iPhone, iPad or Android
phone, nor in Safari itself: the tests use Playwright's build of WebKit, the
engine below Safari, on Linux. Reports from real devices are welcome as
[issues](https://github.com/ferrixd/ferrixd/issues).
:::

## Matrix

| Feature | Chrome, Edge (desktop) | Firefox (desktop) | Safari (macOS) | Android: Chrome | Android: Firefox | iPhone, iPad |
| --- | --- | --- | --- | --- | --- | --- |
| Chat, history, search, reactions, replies | yes (T) | yes (T) | yes (E) | yes (E) | yes (D) | yes (E) |
| Encrypted files | yes (T) | yes (T) | yes (E) | yes (D) | yes (D) | yes (D) |
| Voice messages | yes (D) | yes (D) | yes (D) | yes (D) | yes (D) | yes (D) |
| Reconnecting without losing messages (up to 550 per conversation) | yes (T) | yes (T) | yes (E) | yes (D) | yes (D) | yes (D) |
| Audio and video calls | yes (T) | yes (T) | yes (D) | yes (D) | yes (D) | yes (D) |
| End-to-end encrypted calls | yes (T) | 117 (T) | 15.4 (D) | yes (D) | 117 (D) | 15.4 (D) |
| Sharing the screen | yes (T) | yes (D) | yes (D) | **no** | **no** | 27 (D) |
| Sharing sound with the screen | tabs; the whole system on Windows and ChromeOS (D) | **no** | **no** | – | – | **no** |
| Watching a shared screen | yes (T) | yes (D) | yes (D) | yes (D) | yes (D) | yes (D) |
| Choosing the speaker | yes (D) | 116 (D) | 18.4 (D) | the system | the system | 18.4 (D) |
| Front and rear camera | – | – | – | yes (D) | yes (D) | yes (D) |
| Picture in picture | yes (D) | 153 (D) | yes (D) | 105 (D) | **no** | yes (D) |
| Full screen for calls | yes (D) | yes (D) | 16.4 (D) | yes (D) | yes (D) | iPad only (D) |
| Screen stays on during a call | yes (D) | 126 (D) | 16.4 (D) | yes (D) | 126 (D) | 18.4 (D) |
| Passkeys | yes (D) | yes (D) | yes (D) | yes (D) | yes (D) | yes (D) |
| Installing as an app | yes, offered in the settings (D) | see [below](#installing) | 17 (D) | yes, offered in the settings (D) | from the menu (D) | from the Share menu (D) |
| Starting without a network | yes (T) | yes (D) | yes (D) | yes (D) | yes (D) | yes (D) |
| Notifications while the page is open | yes (D) | yes (D) | yes (D) | yes (D) | yes (D) | only [installed](#notifications) (D) |
| Notifications while it is closed ([Web Push](/guide/web-push)) | yes (D) | yes (D) | macOS 13 (D) | yes (D) | yes (D) | 16.4, only [installed](#notifications) (D) |

A number is the first version that has the feature. The client looks for each
one when it needs it and hides what is missing, so an older browser loses a
feature, not the chat.

Chrome, Firefox and other browsers on the iPhone and iPad use Apple's engine
and behave like Safari there.

## Installing as an app {#installing}

- **Chrome and Edge**, on a computer or Android: *Settings → Appearance →
  Install*, or the button in the address bar.
- **iPhone and iPad**: *Share → Add to Home Screen*.
- **Safari on a Mac**: *File → Add to Dock*.
- **Firefox on Android**: *Add to Home screen* in the menu.
- **Firefox on a computer** ignores the web app's manifest. The client runs in
  a tab there, with everything but its own window.

The installed app opens in its own window and starts without a network; the
messages need one. It updates itself: when the server has a newer version, it
offers to reload.

## Notifications {#notifications}

- Opt in under *Settings → Notifications*. The browser asks once; after a
  refusal, only its own site settings can change that.
- **On the iPhone and iPad** a web page may not notify at all. Put the app on
  the Home Screen and open it from there first.
- A desktop browser that is not running shows nothing until it runs again.
  Phones deliver regardless.
- Battery savers of some Android makers delay or drop notifications.

## Calls on phones

- **Keep the app in front.** iOS pauses the camera when the app goes to the
  background or the screen locks, and may pause the microphone. Android
  browsers usually go on with the sound while the call's notification is
  shown. The client keeps the screen on during a call where it can.
- **Earpiece, loudspeaker, headset**: the system decides. The client marks the
  call as one (`audioSession`, Safari), so that iOS treats the sound like a
  call's. Plugged-in and Bluetooth headsets are used when they connect.
- **Another call coming in** takes the microphone. The client says that the
  microphone was lost and picks it up again if it can.
- **Changing between Wi-Fi and mobile data** interrupts a call for some
  seconds. [Measured](/reference/media-quality#changing-networks)

## Passkeys

Passkeys need `[passkeys]` on the server with the client's address in
`origins`. Which passkeys a device offers (its own, a password manager's, a
phone's by QR code, a USB key) is up to the browser and the system. A passkey
is bound to the server's domain name.

## Calls through company networks

Browsers send media directly where they can. Networks that block UDP need a
TURN server with TLS (`turns:`) in `[calls]`; see
[Calls & E2EE](/guide/calls-e2ee#calls).
