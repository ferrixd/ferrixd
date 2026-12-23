# Writing Documentation

How the pages under `docs/` are written, so that new ones fit in. The site is
built with [VitePress](https://vitepress.dev/) from Markdown; what a program
can check of these rules, CI checks.

## Try it

Node 24 or newer, in `docs/`:

```sh
npm ci
npm run dev            # http://localhost:5173/ferrixd/, updates as you type
npx playwright install chromium   # once, for the checks in a browser
npm run check          # style, build, links, accessibility, size: what CI runs
```

## Where a page goes

| Folder | For | Answers |
| --- | --- | --- |
| `guide/` | people who run or use a server | how do I …? |
| `reference/` | people who look something up | what exactly does … do? |
| `internals/` | people who work on ferrixd | how and why is it built this way? |
| `adr/` | the same | what was decided, and why? |

The folder is the address, and the address stays. The place in the menu is
independent of it: `.vitepress/navigation.mts` lists every page once, by what
a reader wants to do, and gives breadcrumbs and *Previous*/*Next* as well.

**A page that moves** or disappears leaves its address behind: add it to
`redirects` in the same file. The same goes for headings others link to: give
the changed heading its old anchor, `## New words {#old-words}`.

## Language

- Simple words and short sentences. Many readers' first language is not
  English.
- Speak to the reader: "set `motd`", not "the `motd` key can be set".
- The most important thing first, then conditions, then details.
- Say what is not possible, not tested or not safe, in the same place. No
  promises: "tested with …" instead of "works everywhere".
- Numbers come with what was measured and where.
- Write **ferrixd** in lower case, also at the start of a sentence, and
  IRCv3, WebSocket, GitHub, JavaScript, SQLite. British or American spelling,
  but one of them on a page.
- An *operator* runs a server or has `OPER` rights there; a *channel
  operator* has `@` in a channel. A *link* connects two servers, a *client*
  connects to one. *Federation* is the network of linked servers.

## Structure

- One title (`#`), then `##` and `###` without skipping a level. Headings are
  short, in sentence case, and have no punctuation at the end.
- The first paragraph says what the page is about and for whom.
- A link's text says where it leads: "see [TLS](/guide/tls)", never "click
  here". Link to pages as `/guide/tls`, without an ending.
- Every column of a table has a header. A table is for comparing; one fact
  per line is a list.

### Front matter

```md
---
maturity: beta
since: '1.7'
keywords: [push notifications, VAPID]
---

# Web Push
```

| Key | Effect |
| --- | --- |
| `maturity` | the label at the top: `stable`, `beta`, `experimental`, `deprecated` or `planned`, as in [Feature Maturity](/reference/maturity) |
| `since` | the release that brought the feature |
| `keywords` | words a reader may search for and the page does not use |

For a part of a page, put the label in the text:
`<Maturity level="experimental" since="1.4" />` is
<Maturity level="experimental" since="1.4" />, and `<Maturity since="1.15" />`
is <Maturity since="1.15" />.

## Code

Every block names its language; output, IRC lines and everything else without
one are `text`. A name in brackets goes above the block:

````md
```toml [ferrixd.toml]
[server]
name = "irc.example.org"
```
````

```toml [ferrixd.toml]
[server]
name = "irc.example.org"
```

- Commands without a prompt, so that they can be copied; output in a block of
  its own.
- Examples work as they are. Use `example.org`, and never a real password,
  key or address.

**Tabs** are for the same thing on different platforms, not for different
steps:

````md
::: code-group

```sh [Linux]
systemctl restart ferrixd
```

```powershell [Windows]
Restart-Service ferrixd
```

:::
````

::: code-group

```sh [Linux]
systemctl restart ferrixd
```

```powershell [Windows]
Restart-Service ferrixd
```

:::

## Notes

Rarely more than one or two on a page. The kind says what happens to a reader
who skips it:

::: info
Nothing: background. `::: info`
:::

::: tip
They miss something useful. `::: tip`
:::

::: warning
Something does not work, or surprises them. `::: warning`
:::

::: danger
They lose data, or their server is open to others. `::: danger`
:::

Each takes a title: `::: warning Back up first`. Long asides that only some
need go into `::: details Title`.

## Diagrams

A drawing in characters, with a caption that says what it shows:

````md
::: diagram A client reaches the server through a proxy.

```text
client ── TLS ──► proxy ── 127.0.0.1 ──► ferrixd
```

:::
````

::: diagram A client reaches the server through a proxy.

```text
client ── TLS ──► proxy ── 127.0.0.1 ──► ferrixd
```

:::

At most 80 characters wide. A drawing never says something the text does not:
some readers hear the page. Pictures need a text that describes them, and
`width` and `height`; prefer SVG.

## Design

Colours, fonts and spacing are tokens in `.vitepress/theme/tokens.css`, for
the light and the dark theme. The other style sheets only use them. The same
theme also builds the pages of older releases, so it must not depend on
something only new pages have.

## What CI checks

| Command | Fails on |
| --- | --- |
| `npm run check:style` | a page without exactly one title, a skipped heading level, a block without a language, a table column without a header, "click here", wrong spelling of the names above |
| `npm run build` | links to pages that do not exist, redirects to or from the wrong page |
| `npm run check:links` | links to headings, or to files of this repository, that do not exist |
| `npm run check:site` | anything WCAG 2.2 AA that a program can find, in both themes; scrolling sideways at 320 pixels; requests to other sites; a page over the budget; a search that misses its page |

The budgets and the searches with the page each should find are in
`scripts/site-checks.mjs`. When readers do not find a page, add their query
there. A program finds only part of the accessibility problems: also use the
page with the keyboard, and at 200 % zoom.
