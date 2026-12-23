# Client Compatibility

Which IRC clients were tried with ferrixd, in which version, and what of
ferrixd's features they show. Any client that speaks IRC can connect and
chat; the differences are in the newer features.

## Tested clients

Tested on 2026-12-22 with ferrixd 1.12, on Linux:

| Client | Version | Kind |
| --- | --- | --- |
| [WeeChat](https://weechat.org/) | 4.10.6 | terminal |
| [Irssi](https://irssi.org/) | 1.4.5 | terminal |
| [HexChat](https://hexchat.github.io/) | 2.16.2, the last release: the project is archived | desktop |
| [Halloy](https://halloy.chat/) | 2026.10.1 | desktop |
| [The Lounge](https://thelounge.chat/) | 4.5.2 | self-hosted web client that stays connected |
| [ferrixd's web client](/guide/web-client) | 1.14 | web |

Each client connected to a real server, with its default settings apart
from the address and the login. A second user then sent it messages with
history, replies, reactions, multi-line messages and a deletion. What the
table says is what appeared on the client's screen and what it sent, as
recorded between client and server. The web client is covered by its own
tests instead. This was done by hand and is not repeated by CI, so a later
version of a client may do more.

## Features

✅ works · ➖ usable, but without the feature (see the note) · ❌ no

| Feature | WeeChat | Irssi | HexChat | Halloy | The Lounge | Web client |
| --- | --- | --- | --- | --- | --- | --- |
| TLS 1.3 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Post-quantum key exchange | ❌ ¹ | ❌ ¹ | ❌ ¹ | ✅ | ✅ | depends on the browser |
| Login with SASL `PLAIN` | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Login with SASL `SCRAM-SHA-256` | ✅ | ❌ | not tested | not tested | not tested | ✅ |
| Registering an account | ➖ ² | ➖ ² | ➖ ² | ➖ ² | ➖ ² | ✅ |
| Server time on messages | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Messages from before joining (`draft/chathistory`) | ❌ | ❌ | ❌ | ✅ | ❌ ³ | ✅ |
| Read markers across devices | ❌ | ❌ | ❌ | ✅ | ❌ | ✅ |
| Replies shown with what they answer | ➖ ⁴ | ➖ ⁴ | ➖ ⁴ | ✅ | ➖ ⁴ | ✅ |
| Reactions shown | ❌ | ❌ | ❌ | ✅ | ❌ | ✅ |
| Deleted messages disappear | ❌ ⁵ | ❌ ⁵ | ❌ ⁵ | ✅ | ❌ ⁵ | ✅ |
| Multi-line messages shown as one | ✅ | ➖ ⁶ | ➖ ⁶ | ✅ | ➖ ⁶ | ✅ |
| Multi-line messages sent as one | ✅ | ➖ ⁶ | ➖ ⁶ | ✅ | ➖ ⁶ | ✅ |

1. The build tested used `secp384r1`. That depends on the TLS library the
   client is built with, not on ferrixd.
2. No dialog for it, but the command works, typed as it is:
   `/quote REGISTER * * <password>` (in Halloy `/raw REGISTER * * <password>`)
   registers the current nick and logs in. Afterwards, set up SASL in the
   client. On a server that requires e-mail verification, give the address
   in place of the second `*` and
   [confirm it with `VERIFY`](/guide/accounts#e-mail-verification-verify)
   first.
3. The Lounge stays connected and keeps its own history from the moment it
   joined.
4. The reply arrives as an ordinary message.
5. The message stays on the screen. It is gone from the server's history.
6. Each line is a message of its own.

## Settings

Connect to port 6697 with TLS. For a server with a self-signed certificate
pin the fingerprint or accept the certificate explicitly.

::: code-group

```text [WeeChat]
/server add example irc.example.org/6697 -tls
/set irc.server.example.sasl_mechanism scram-sha-256
/set irc.server.example.sasl_username alice
/set irc.server.example.sasl_password secret
/set irc.server.example.autojoin "#lobby"
/connect example
```

```text [Irssi]
/network add -sasl_mechanism PLAIN -sasl_username alice -sasl_password secret example
/server add -auto -tls -tls_verify -network example irc.example.org 6697
/channel add -auto #lobby example
/connect example
```

```toml [Halloy]
[servers.example]
nickname = "alice"
server = "irc.example.org"
channels = ["#lobby"]

[servers.example.sasl.plain]
username = "alice"
password = "secret"
```

:::

In **HexChat**, choose *SASL (username + password)* as the login method in
the network's settings. In **The Lounge**, choose *Username + password
(SASL PLAIN)* under *Authentication*.

## Only in the web client

These need ferrixd's own [web client](/guide/web-client):

- voice and video [calls](/guide/calls-e2ee), and screen sharing;
- [end-to-end encrypted uploads](/guide/uploads#end-to-end-encryption).
  Other clients see a link, which opens in a browser while the web client
  is served;
- voice messages with a waveform (other clients see a link to the audio
  file).

Passkeys, [push notifications](/guide/web-push) and
[profiles](/guide/accounts#profiles) are available to any client that
implements them. Halloy asks for profile data (`draft/metadata-2`); the
other four do not, and none of the five uses passkeys or push with ferrixd.

## Known limitations

- **HexChat is no longer developed.** It works for plain chat; do not
  expect newer features.
- **Clients without `draft/chathistory`** start with an empty channel after
  a reconnect. Use a client that stays connected, or one that fetches
  history.
- **Deletion is a request.** Clients that do not know it, bouncers and logs
  keep the message.
- **Not tested:** mobile clients, bouncers such as soju and ZNC, and the
  clients above on Windows and macOS.
