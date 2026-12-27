---
maturity: beta
since: '1.17'
keywords: [URL, unfurl, thumbnail, Open Graph]
---

# Link Previews

When somebody posts a link in a channel, the server can read the page once and
send its title, description and picture to everyone there. The readers' clients
ask the site for nothing, so the site does not learn their addresses. This page
is for operators, and for authors of clients.

## Switch them on

Link previews are off by default:

```toml [ferrixd.toml]
[link_previews]
enabled = true
image_dir = "/var/lib/ferrixd/previews"   # without it: no pictures
```

Pictures are served by the [`[web]` listener](/reference/config#web-optional) at
`/previews/…`, so `image_dir` needs it. ferrixd creates the directory. All keys are
in the [reference](/reference/config#link-previews-optional); `REHASH` applies them.

::: warning Sites see the address of your server
Whoever posts a link makes your server ask that site. The site sees the server's
address and that somebody posted the link. If your server's address is a secret
(behind a reverse proxy, for example), leave previews off.
:::

## What is read, and what is not

- Only the first link of a `PRIVMSG` to a channel, and only `https://` on the usual
  port. The message itself is delivered at once.
- Never links in direct messages, in messages to `@#channel`, or in messages marked
  as encrypted. Links to files on this server are not read either.
- Only hosts whose addresses are all public. This is checked for every redirect, and
  the connection goes to the address that was checked.
- Never this server itself, also behind NAT or a reverse proxy: ferrixd looks up the
  addresses of its own names (`[server] name`, the address of `[web]` and the domains
  of `[tls.acme]`) and asks nothing that has one of them. While the DNS does not
  answer for one of its names and never did, there are no previews.
- At most 1 MiB of a page and 5 MiB of a picture, 8 seconds per request and three
  redirects. Four previews are made at once, and 6 a minute for each user.
- A link is read once an hour, however often it is posted. Its preview, or that there
  is none, is kept for that time.

A protected service that trusts requests from your server's address, on a **public**
address of another machine, can be asked by any user who posts a link to it. ferrixd
cannot tell such a service from a website. Use a password there, not only the address,
and tell ferrixd to stay away from it. The same goes for a public address of this
server that none of its names has:

```toml [ferrixd.toml]
[link_previews]
enabled = true
blocked_hosts = ["203.0.113.0/24", "*.intern.example.org"]
```

## Pictures

JPEG, PNG and WebP pictures are decoded and written again as a small JPEG (at most
640×640 pixels). Nothing else of the original file is kept, and other formats are
refused. This happens in a process of its own, so a harmful file cannot stop the
server. That process is ferrixd once more. Where there is no `/proc` (macOS, Windows,
FreeBSD), it only runs if the program file is unchanged since the start: after an
update, new previews have no picture until you restart the server.

They are deleted after 30 days, or earlier if they need more than 256 MiB together.

## In a channel

Channel operators switch previews off with the mode `+W`:

```text
MODE #channel +W
```

The mode counts on all linked servers of version 1.17 or newer. In the web client it
is in the channel settings. There, each user can also hide all previews: Settings →
Appearance → *Show previews of links*.

## For client authors

ferrixd uses the
[link-preview tags](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/link-preview.md)
of the Obby project. A preview is a `TAGMSG` from the server, for clients with
`message-tags`. `+reply` names the message:

```text
@+reply=42T-01;obsidianirc/link-preview-title=An\sArticle;obsidianirc/link-preview-snippet=What\sit\ssays;obsidianirc/link-preview-meta=https://chat.example.org/previews/0f….jpg;msgid=42T-02 :irc.example.org TAGMSG #channel
```

| Tag | Content |
| --- | --- |
| `obsidianirc/link-preview-title` | the title, at most 500 bytes; always there |
| `obsidianirc/link-preview-snippet` | the description, at most 500 bytes |
| `obsidianirc/link-preview-meta` | the address of the picture |

- Clients cannot send these tags. The server also takes them off messages that users
  of linked servers send.
- In the history, a preview comes with its message, like a
  [reaction](/reference/chathistory#reactions-with-their-message), but the limit for
  reactions does not count for it.
- On linked servers, the server a message was sent on makes the preview. Its picture
  is on that server. The web client shows only pictures of its own server, the text
  always.
- A deleted message gets no preview, and the one it has is deleted with it, on linked
  servers too.
