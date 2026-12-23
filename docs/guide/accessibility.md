# Accessibility

The [web client](/guide/web-client) aims at **WCAG 2.2, level AA**. This page
says what that means in practice, how it is checked, and what is known not to
work.

This is the project's own assessment. No outside auditor has tested the
client, and nobody has yet tested it systematically with a screen reader
([below](#not-tested)).

## Using it

**With the keyboard.** Everything works without a pointer. `Ctrl+/` (`⌘/` on
a Mac) lists the shortcuts.

| Keys | What they do |
| --- | --- |
| `Ctrl+K` | go to a conversation, or join a channel |
| `Alt+↑` / `Alt+↓` | previous or next conversation; with `Shift`, only unread ones |
| `Ctrl+Shift+F` | search messages |
| `Ctrl+,` | settings |
| `↑` / `↓`, `Home` / `End` | move between messages, once one has the focus |
| `Tab` on a message | its links, reactions and actions |
| `Alt+M`, `Alt+V`, `Alt+S`, `Alt+H`, `Alt+F`, `Alt+P` | in a call: microphone, camera, screen, hand, full screen, participants |

The message list is one stop for the `Tab` key, however long it is. Dialogs
keep the focus inside, close with `Escape` and give the focus back.

**With a screen reader.** New messages in the open conversation are read out
as they arrive, older ones that are loaded are not. Joining, leaving, sharing
a screen and raised hands are announced in calls. Unread counts are part of
the name of a conversation.

**With low vision.** Text and controls keep the AA contrast in both themes.
The layout works at 200 % text size and at a width of 320 pixels. Windows
high contrast colours are supported.

**With less motion.** Animations are switched off when the system asks for
reduced motion.

## How it is checked

| What | How | When |
| --- | --- | --- |
| Names, roles, structure, contrast as rendered | axe-core's rules for WCAG 2.0, 2.1 and 2.2 A and AA, on every main view, in light and dark, on a desktop and an emulated phone (`web/e2e/a11y.spec.ts`) | every push, in Chromium, Firefox and WebKit |
| The same on a running call | axe-core again (`web/e2e/calls.spec.ts`) | every push, in Chromium and Firefox (WebKit's test build has no camera) |
| Contrast of every colour pair in use | calculated from the design tokens (`web/test/contrast.test.ts`) | every push |
| Keyboard use | a test that logs in, joins, reads, replies and opens settings without a pointer | every push |
| Focus in dialogs | the same test | every push |
| Announcements | that new messages reach the live region and old ones do not | every push |
| Reflow | 320 pixels wide with 200 % text | every push |
| Size of targets | the controls of a call are at least 44 pixels, message actions on a phone at least 36 | every push |

A machine finds perhaps a third to a half of all accessibility problems. These
checks keep solved problems solved; they do not prove conformance.

## Known limitations

- **Calls have no captions** and no transcript. Who relies on them needs a
  separate service.
- **Images have no descriptions.** There is no way to add one when sending,
  and IRC does not carry any. The file name or the link is shown.
- **The waveform of a voice message** is decoration; the player's position is
  a slider that works from the keyboard. There is no transcript.
- **Emoji** are read out by the names the screen reader has for them.
- **Fast channels** can produce more announcements than one can listen to.
  There is no setting yet to announce mentions only.
- **The self view in calls** can be dragged. The button *Move your picture*
  does the same from the keyboard.
- **The admin dashboard** passes the audit in its unit tests, but is not part
  of the browser checks above.

## Not tested {#not-tested}

- Real screen readers (NVDA, JAWS, VoiceOver, TalkBack, Orca).
- Voice control and switch devices.
- By people who depend on any of these.

If something does not work for you, please open an
[issue](https://github.com/ferrixd/ferrixd/issues). Say which browser and
which assistive technology you use.
