# Web Client Review (1.14)

What was wrong with the web client's interface before 1.14, in order of
importance, and what was done about it. It is the record behind issues
[#150](https://github.com/ferrixd/ferrixd/issues/150) (the whole client) and
[#149](https://github.com/ferrixd/ferrixd/issues/149) (calls), and a list of
what is still open.

The review was done on 1.13.0 by reading the code and using the client in
Chromium, on a desktop and on emulated phones. It involved no user testing and
no physical phones.

**Priority**: **P1** loses something or blocks a task, **P2** makes a common
task slow or confusing, **P3** is polish.

## Chat

| Priority | Finding in 1.13 | Now |
| --- | --- | --- |
| P1 | A message that could not be sent vanished, or stayed grey without a reason | It stays below the conversation with the reason, and can be sent again, edited or discarded |
| P1 | A channel joined while the client was still connecting was never joined, without a word | The join is kept and sent once connected |
| P1 | Scrolling up could stop loading older messages, and a busy second's messages could come out of order | Pages load until the beginning; order is kept ([regression tests](/internals/test-matrix)) |
| P1 | After a long disconnection only the newest page was fetched, leaving a silent gap | The gap is filled, up to ten pages |
| P1 | A message arriving redrew the whole conversation: 200 messages cost seconds of work, and focus, selection and playing media were lost | Only changed rows are touched ([numbers](#performance)) |
| P2 | No way to search messages, although the server can | Search with `from:` and `in:`; a result opens in place, or with its surroundings |
| P2 | Many conversations, only one list to find them in | `Ctrl+K` goes to any conversation by a few letters |
| P2 | Opening a conversation again lost the reading position and the unsent text | Both are kept, the text even across a reload |
| P2 | No hint about messages arriving below, or where reading stopped | *Latest messages* with a count, and *First unread message* |
| P2 | A new user saw the server's log and an empty sidebar | First steps: join, profile, notifications, shortcuts |
| P2 | Commands and names had to be known by heart | Completion for commands, nicks and channels |
| P2 | A lost connection was a small dot in a corner | A notice above the text field; reading and typing go on |
| P2 | Loading, empty and failed looked alike | Each has its own text, failures a *Try again* |
| P2 | Very long messages filled several screens | Folded, with *Show more* |
| P2 | Message actions only appeared under a mouse | Also on focus and on a tap |
| P2 | The login screen's background moved without end: three processor cores in WebKit, and no way to stop it | Stands still |
| P2 | Settings had to be browsed | A search field; subheadings |
| P3 | Colours written into the styles in several places, slightly different between themes | Tokens only, both themes from the same list, checked against AA |
| P3 | Error messages disappeared after a few seconds and mixed languages | Errors stay longer, can be dismissed, and are translated |
| P3 | With a 12-hour clock, a hidden time doubled the height of rows | Fixed |
| P3 | Deleting a message happened at once | Asks first |

## Installed app

| Priority | Finding in 1.13 | Now |
| --- | --- | --- |
| P2 | The only icon was an SVG: no icon on the iPhone, a cropped one on Android | PNG icons in all needed sizes, one with a safe margin, one for the status bar |
| P2 | Nothing told users that the client can be installed, or that iPhones need that for notifications | *Settings → Appearance*, and a note under *Notifications* |
| P3 | The window's bar was orange in both themes | Follows the theme |

## Calls

| Priority | Finding in 1.13 | Now |
| --- | --- | --- |
| P1 | A headset unplugged during a call left it silent, without a message | Goes on with another device and says so |
| P1 | On a phone the call covered half the screen, with buttons too small and close together | Fills the screen; controls of at least 44 pixels; hanging up set apart |
| P1 | *End for everyone* ended the call on one tap | Asks first |
| P2 | After changing the network a call hung until a timeout | Looks for a new path at once ([measured](/reference/media-quality#changing-networks)) |
| P2 | Icons without names, and a muted microphone hard to tell from an open one | Names under the icons, an inverted button when off |
| P2 | Equal tiles, whoever spoke or shared | Grid or speaker layout, a pin on every tile, a shared screen large |
| P2 | One's own picture took as much room as the others | Floats in a corner of one's choice, or hidden |
| P2 | No way to change between front and rear camera | A button for it, before and during the call |
| P2 | The preview did not tell whether the microphone works | A level meter, and a hint when nothing is heard |
| P2 | Speaking up in a larger call meant interrupting | Raise a hand |
| P2 | The call was in the way of the chat | A small window, picture in picture, or the full conversation |
| P2 | The caller saw a small text while it rang | A waiting screen and a ringback tone |
| P2 | The screen of a phone went dark during a call | Stays on, where the browser allows it |
| P3 | Shortcuts existed but were mentioned in a tooltip | Listed under `Ctrl+/`; more of them |
| P3 | Joining, leaving and sharing were visible only | Also announced to screen readers |

## Performance {#performance}

Measured with `npm run measure`: the client of each version against the same
server, Chromium on the same 4-core Linux machine, the median of three runs.
"First load" is what the login screen needs.

| Measured | 1.13.0 | 1.14.0 |
| --- | --- | --- |
| 200 messages arriving in the open channel: work on the main thread | 5,634 ms | 256 ms |
| Opening a channel with 200 messages: work on the main thread | 124 ms | 61 ms |
| Login screen shown (processor slowed down 4×) | 187 ms | 186 ms |
| Connected after logging in (slowed down 4×) | 508 ms | 486 ms |
| First load, JavaScript (gzip) | 121.8 kB | 140.6 kB |
| First load, styles (gzip) | 10.5 kB | 13.7 kB |
| All JavaScript and styles, calls included (gzip) | 349.9 kB | 372.0 kB |

Raw results: [`web-client.json`](https://github.com/ferrixd/ferrixd/blob/main/loadtest/results/2026-12-23/web-client.json).

The two start-up times are the same within what varies from run to run. The new
features make the first load larger by 22 kB.

## Still open

- **Phones have been emulated only.** See
  [Browser Compatibility](/reference/browser-compatibility).
- **No screen reader has been used** with the client yet. See
  [Accessibility](/guide/accessibility#not-tested).
- **No user testing.** All findings are the developers' own.
- **Call layouts beyond six people** have been tested with stand-ins, not with
  real calls.
- **Bluetooth headsets and the phone's own earpiece** are left to the system;
  a web page cannot switch between them reliably.
- **Announcing only mentions** to screen readers in fast channels.
- **Conversations cannot be sorted or grouped.**
