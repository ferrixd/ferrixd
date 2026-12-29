---
maturity: beta
since: '1.4'
keywords: [admin dashboard, browser, webchat]
---

# Web Client & Admin Dashboard

::: info Maturity
The web client and the admin dashboard are **Beta** — see
[Feature Maturity](/reference/maturity#web-uploads-and-calls).
:::

ferrixd ships a first-party, self-hostable **web client** and an **admin
dashboard**. Both are static bundles (TypeScript on
[bQuery](https://bquery.js.org)) that ferrixd serves itself, so one binary
provides IRC, the browser client, file uploads and administration.

## Serving the web client

Download `ferrixd-web.tar.gz` from the release (the container image already
contains it at `/usr/share/ferrixd/web`) and unpack it:

```sh
mkdir -p /usr/share/ferrixd/web
curl -fsSL https://github.com/ferrixd/ferrixd/releases/latest/download/ferrixd-web.tar.gz \
  | tar -xz -C /usr/share/ferrixd/web
```

Then point `[web]` at it:

```toml
[web]
bind = "0.0.0.0:8443"
client = true
root = "/usr/share/ferrixd/web"
# irc = true      # IRC over WebSocket at wss://<host>:8443/irc (default)
```

Open `https://<host>:8443/`. The client reads `/config.json` from the same
server to learn the network name, the WebSocket path, the upload endpoint and
which features are enabled — no build-time configuration. The same port also
accepts IRC over WebSocket (`/irc`, the same certificate and limits as the
other listeners) and file uploads.

The bundle is plain static files, so it can also be hosted anywhere else
(any web server, a CDN); users then enter the `wss://` address on the login
screen. When you update ferrixd, unpack the matching bundle too; open
tabs and installed apps then [offer to reload](/guide/updates).

### What the server should offer

The client works against any ferrixd with `[web]`, and lights up features
as the server offers them:

| For | Enable |
| --- | --- |
| history that survives restarts, search | `[persistence]` |
| logins and sign-up | accounts; `REGISTER` is open unless you close it, `[account_registration]` for e-mail verification and forgotten passwords |
| attachments and voice messages | `[filehost]` (logged-in users only) |
| the same conversations on phone and laptop | `[multiclient]` (ideally with `always_on = true`) |
| voice and video calls | `[calls]` with STUN/TURN; an SFU (`[calls.sfu]`) for channel calls beyond a few people |

### Endpoints

| Path | What it is |
| --- | --- |
| `/` | the web client (`client = true`) |
| `/config.json` | discovery for the client: network and server name, version, WebSocket path, the least length of a password, whether forgotten ones can be reset, upload URL and upload encryption mode (`"filehost_encryption"`), whether connecting takes an account (`"account_required"`), and whether registration, calls, E2EE and passkeys (`"passkeys"`) are available |
| `/irc` | IRC over WebSocket (`irc = true`) |
| `/upload`, `/files/…` | file uploads and downloads (`[filehost]`); a browser tab opening an encrypted upload gets the decrypting viewer `view.html` |

### Behind a reverse proxy

ferrixd terminates TLS itself and can face the internet directly — that is
the recommended setup. If you must put it behind nginx, Caddy or similar,
bind `[web]` to loopback with `tls = false`, set `public_url` to the
address users see, name the proxy in
[`[proxy] headers_from`](/guide/deployment#behind-a-proxy) so that limits and
bans see the users and not the proxy, and pass WebSocket upgrades for `/irc`
through. Mind two more things:

- Uploads are capped by the proxy as well (nginx: `client_max_body_size`).
- `/files/…` answers a browser tab (`Sec-Fetch-Dest: document`) with the
  decrypting viewer and everything else with the ciphertext, marked
  `Vary: Sec-Fetch-Dest`. Pass that request header through unchanged
  (nginx and Caddy do by default), and if the proxy caches, let it honour
  `Vary` — or don't cache `/files/` at all.

### Features

- **Login**: with just a nickname (no account), with an account (SASL SCRAM-SHA-256 with a PLAIN
  fallback), with a **passkey** (SASL `WEBAUTHN`, when `[passkeys]` is on),
  or by creating an account in the client (`draft/account-registration`,
  including e-mail verification codes). Passkeys are added, renamed and
  removed under Settings → Security, which also shows whether the
  connection uses post-quantum key exchange.
- **Profiles**: avatar, display name, pronouns, status, bio, homepage,
  location, time zone and accent colour (`draft/metadata-3`, saved on the
  account). Avatars appear in messages and the member list; clicking a name
  opens a profile card with the person's local time. An avatar hosted on
  another site shows initials unless Settings → Appearance → "Load images
  and avatars from other sites automatically" is on (off by default: that
  site would see the reader's IP address). This server and its configured
  `[filehost]` count as trusted and always load, even when the file host
  is on another site, so that host receives the requests.
- **Conversations**: channels and direct messages, a member list with
  prefixes and away state that can be searched, topics, nick changes, `/join`,
  `/msg`, `/me`, `/topic`, `/away`, `/nick`, `/quote` (`/help` lists them all,
  and Tab completes commands and names; on ferrixd 1.17 and later also what
  follows `/quote`). `Ctrl+K` goes to a conversation by a
  few letters. Each one keeps its unsent text and its reading position. After
  a reload, the channels and the direct conversations are back, those with a
  channel key too.
- **Bots of a channel** with `/bots` or in the channel settings: add one, remove it, or
  ask for it — [bots in channels](/guide/channel-bots).
- **Commands of bots**: after `/`, the commands of the bots in the conversation
  are offered, too, with their options. The answer shows the call it belongs to —
  [bot commands](/guide/bot-commands).
- **Steps of bots**: what a bot does before it answers, folded under your question,
  with buttons to stop it or to allow a step — [bot steps](/guide/bot-steps).
- **Finding channels**: the magnifying glass next to *Channels*, or `/list`,
  shows the public channels with topic and number of members. On a network
  with more than 1,000 channels, the server does the searching.
- **Moderation**, for channel operators: kick, ban, mute, give operator status
  and voice on a member's profile card, or with `/kick`, `/ban`, `/unban`,
  `/mute`, `/unmute`, `/op`, `/deop`, `/voice`, `/devoice`, `/mode` and
  `/invite`. A ban names the account if there is one, else the host, and can end by
  itself: `/ban nick 2h`, also `30m`, `1d` or `1w`. If
  somebody else takes the nick before you confirm on the card, nothing happens. The
  button *Channel settings* changes the topic, modes, key and member limit,
  and lifts bans. Messages of others can be deleted.
- **Ignoring people**, on their profile card or with `/ignore` and
  `/unignore`: their messages, reactions, typing notices, invitations and
  calls stay away. The list names accounts where it can, so a new nick does
  not get around it. It is kept in this browser for each account
  (Settings → Security); for one that applies on every client, use
  [`SILENCE`](/reference/commands#queries).
- **Search** (`Ctrl+Shift+F`): messages in the channels you are in and your
  own direct messages, when the server has `[persistence]`. `from:alice` and
  `in:#rust` narrow it down.
- **Sending** tells you when it failed, and why: the message stays below the
  conversation to be sent again, edited or discarded.
- **Modes of other servers** that the client does not know: the channel settings show
  them with the name the server gives them.
- **Modern IRC**: history with infinite scroll in both directions
  (`draft/chathistory`; at most 1,000 lines are kept loaded), unread counts and read markers synced across devices
  (`draft/read-marker`), multi-line messages (`draft/multiline`; a line
  longer than one IRC line is sent in pieces joined with
  `draft/multiline-concat`, or as several messages without multiline), replies,
  emoji reactions, typing indicators (yours can be switched off under Settings
  → Appearance), deleting your own messages (`draft/message-redaction`),
  `server-time`, `echo-message`. Broadcasts of operators (`WALLOPS`) are shown
  to those who set `/mode <your nick> +w`.
- **Your account** (Settings → Security): change password and e-mail address,
  see your connected devices and log out the others, delete the account. A forgotten password can be
  [reset](/guide/accounts#forgotten-password) from the login screen when the
  server sends mail. The IRC command behind it cannot carry a *current*
  password that contains a space or begins with a colon: reset such a password
  by e-mail instead.
- **Files and voice messages**: attach, paste or drop files, several at once.
  Each shows its progress and can be cancelled, or tried again if it failed.
  The microphone
  button records a voice message (Ogg/Opus where the browser can, else
  WebM/Opus) with a timer and a live waveform; Escape discards it, Enter
  sends it. Files, voice messages and avatars are **end-to-end encrypted in
  the browser** before they are uploaded to `[filehost]` (with the password
  or, after a passkey login, an `ACCOUNT TOKEN`); the server stores only
  ciphertext and the key travels in the link's `#fragment` — see
  [End-to-end encryption](/guide/uploads#end-to-end-encryption). The link
  is sent as a message, and opening it in any browser decrypts it locally,
  so people on every IRC client can play it; ferrix clients add the client tag
  `+ferrix.chat/voice=<milliseconds>.<waveform>` and show a player with a
  seekable waveform and 1×/1.5×/2× speed. HTTPS image and video links are
  previewed inline (plain `http://` links only on this server's own
  address); those on another
  site than this server or its file host load after a click, or at once
  with the setting above.
- **Calls**: voice and video calls with users (phone and camera buttons in
  a direct conversation) and in channels (start or join from the channel
  header; everyone on the channel sees a running call). A preview lets you
  check camera and microphone and pick devices before joining; during a
  call you can mute (Alt+M), switch the camera (Alt+V), change devices and
  the speaker, share your screen **with its sound** (a tab's, a window's
  or the whole system's audio, where the browser offers it), invite
  channel members and — as a
  moderator — mute, remove or ban participants. The call sits above the
  messages, fills the conversation, or shrinks to a small window; show
  someone large with the pin on their picture, or whoever speaks with the
  speaker layout. Raise a hand (Alt+H), and move your own picture to another
  corner or hide it. On a phone, a button changes between the front and the
  rear camera. Calls are end-to-end
  encrypted when the server's policy allows it (`e2ee` not `"off"`),
  encryption is chosen for the call (always for 1:1 calls the browsers
  can encrypt; for a channel call when it is started with encryption, or
  the server requires it), and every participant's browser supports it.
  The lock in the call header shows whether the current call is encrypted,
  with a safety code to compare. Speakers are highlighted, weak connections marked,
  and a dropped connection rejoins the call automatically. Incoming calls
  ring on every open device (with a system notification when the tab is in
  the background) and stop ringing when one device answers. Settings let
  you choose who may call you. See [Calls](/guide/calls-e2ee#calls).
- **Encrypted conversations** <Maturity level="experimental" since="1.17" />: the lock in the
  header turns [end-to-end encryption](/guide/encryption#end-to-end-encryption-of-messages) on and shows
  who can read, when the server offers it.
- **Mobile-first**: single-pane layout with drawers and edge swipes on
  phones, safe-area insets, the composer stays above the on-screen keyboard,
  44 px touch targets.
- **Notifications** while the tab is in the background, for mentions and
  direct messages; a click opens the conversation. **Push notifications** (opt-in, Settings → Notifications) for mentions
  and direct messages while the tab is closed, when the server enables
  [Web Push](/guide/web-push); payloads are encrypted for the browser.
- **Installable** as an app (Settings → Appearance), which also starts
  without a network; reconnects with backoff and
  on network change or when the tab becomes visible again, and fetches what
  was said meanwhile. [What works in which browser](/reference/browser-compatibility).
- Light/dark theme, comfortable or compact density, English and German.
- **Keyboard and screen readers**: everything works without a pointer
  (`Ctrl+/` lists the shortcuts). See [Accessibility](/guide/accessibility).

### Security

The client is served with a strict Content-Security-Policy (`script-src
'self'`, no inline script, no framing). It renders messages as text — never
HTML. Saved logins ("Remember me") live in the browser's local storage on
that device only; leave the box unticked on shared computers. Direct
conversations and channel keys are kept there, too; logging out removes them.

## Admin dashboard

```toml
[admin]
bind = "127.0.0.1:8080"
overrides = "/var/lib/ferrixd/overrides.json"
```

Open `http://127.0.0.1:8080/` (from the server, or through an SSH tunnel:
`ssh -L 8080:127.0.0.1:8080 server`) and log in with an
[`[[operators]]`](/reference/config)
credential.

- **Overview**: users, channels, servers, accounts, messages, commands and
  new connections (live chart with current, average and peak values),
  uptime, certificate expiry (with a warning banner when it runs low, and a
  drain banner), quick actions and the busiest commands with their mean
  latency. The cards for users, channels, servers, accounts and the
  certificate open the matching section.
- **Runtime switches**: open/close account registration, calls, E2EE and
  multiclient without editing the config. A switch overrides the file across
  `REHASH`; with `overrides` set it also survives restarts. The same switches
  are available as `ferrixd ctl settings` / `ferrixd ctl set`.
- **Users**: filters (operators, logged in or not, away, without TLS, idle, new),
  details, server notices, kill and ban (the ban dialog suggests the mask and
  previews which local users it would hit); several users at once.
- **Channels**: registered channels with their founder (also empty ones),
  register, drop, set modes as the server.
- **Accounts**: create (with a password generator and optional e-mail),
  set password, delete, and who is online with each account.
- **Bans**: all K/G/D-lines in one table with who set them and when, how many
  local users each matches now, when they end, bulk removal, and purging
  everything a plugin set. A new ban can have a length, and its mask an address
  range (`203.0.113.0/24`).
- **Links**: the server tree, connect, SQUIT. **Plugins**: counters, revoke
  grants, jump to a plugin's bans.
- **Server**: rehash, certificate reload, log filter, announcements to every
  user, a console for `ferrixd ctl` commands (all but `drain` and `backup`,
  which need the local control socket; for `account create` and
  `account set-password` everything after the account name is kept out of
  its history and Activity). The console splits on spaces, so a password
  is one word there and a password with spaces is refused. `account
  create` takes only a name and a password in the console (anything more
  is refused, an e-mail address too, since it could not be told apart
  from a second password word): create an account with an e-mail address
  in the Accounts form, and set passwords with spaces with `ferrixd ctl`,
  quoted. Also there: the command reference.
- **Activity**: what this browser did through the dashboard (kept locally,
  exportable as CSV).

Every table can be searched (`-word` excludes) and sorted; the data tables
(users, channels, accounts, bans and the like) also export as CSV.
Irreversible actions ask in a dialog; deleting an account or dropping a
channel needs its name typed. The address bar keeps the section and search
(`#users?q=alice`), so views can be bookmarked and the back button works.
Keyboard: `1`–`9` switch sections, `/` searches, `r` refreshes, `a` toggles
auto-refresh, `t` cycles the theme, `?` lists the shortcuts. When the session
ends the dashboard returns to the login form.

`[admin]` needs no `[control]` section; the dashboard runs the operations
in-process. It serves `admin.html` from `[admin] root` (default: `[web]
root`), so it needs the same web bundle on disk even if you do not serve
the client.

The API behind it (`/api/…`) runs the same operations as
[`ferrixd ctl`](/reference/cli#ferrixd-ctl) except `drain` and `backup`,
which stay on the local control socket.

### Security model

- Loopback-only unless `tls = true` (the config is refused otherwise).
- Sessions are 256-bit random tokens in an `HttpOnly`, `SameSite=Strict`
  cookie (`Secure` with TLS), expiring after `session_secs`.
- With an [operator class](/guide/operators#operator-classes), logging in needs
  the `dashboard` privilege, and each action the one its command needs.
- An operator block's `hosts` restriction applies to the dashboard too: the
  peer address must match (masks naming a nick or user never do).
- Failed logins count towards the server-wide throttle (10 per IPv4 address
  or IPv6 /64 within 10 minutes); failures are logged as
  `admin.login_failed`.
- Every state-changing request must carry an `X-Ferrixd-Admin: 1` header and
  no CORS is ever granted, so other sites cannot forge requests.
- Every command is logged as `admin.command` with the operator's name.

## Development

How it is built, and how to add to it, is in
[Web Client Architecture](/internals/web-client).

```sh
cd web
npm ci
npm run dev        # proxies /irc, /config.json, /upload, /files to https://localhost:8443
npm test           # protocol, SCRAM (RFC 7677), chat model and accessibility tests
npm run build      # → web/dist
```
