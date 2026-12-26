---
title: Bot Steps
description: See what a bot is doing while it works, stop it, or allow a step. For users and for authors of bots.
maturity: beta
since: '1.17'
keywords: [bot, steps, workflow, approval, draft/bot-tools, plugin]
---

# Bot Steps <Maturity since="1.17" />

Some bots need a while for an answer, because they search, read files or run
commands first. Such a bot can show each step. You see what it is doing, and you can
stop it or allow a step that it asks about.

ferrixd uses the extension `draft/bot-tools` of the
[Obby project](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/bot-tools-and-workflow.md).
Its name says draft, but it is not an IRCv3 draft. There is nothing to turn on.

## In the web client

The steps are folded under the message that started them. Open them with a click. If
that message is not there, the bot gets a line of its own.

Depending on the bot, you find these controls:

- **Allow** and **Refuse**, for a step that waits for a decision. It is unfolded by itself.
- **Stop**, to end all of it.
- A field to tell the bot something while it works.

You see them if you asked the bot, or if you are an operator of the channel. The field
is only for the one who asked. A bot that is not marked as a bot says so there: be
careful with what it asks you.

After ten minutes without news, the client shows that the bot is no longer heard of.

The steps are **not kept in the history**. Whoever joins later sees the answer, but not
how the bot got there.

## For authors of plugins

The bot of a plugin reports with the host function `bot_workflow`, and gets the
decisions in the hook `ferrix_on_bot_action`. The
[plugin ABI](/reference/plugin-abi#steps-of-a-bot) describes both. The server does the
rest: it knows who asked, lets only those people decide, and cuts long texts into pieces.

::: warning Steps can give secrets away
Everybody in the channel sees the steps, with the input and the result of each tool.
Leave out passwords, keys, private messages, and what only the person who asked may
see. If in doubt, send the name of the tool and no `content`.
:::

## For authors of other bots

A bot that connects as a client uses the capabilities `message-tags`, `batch` and
`draft/bot-tools`. All it says is in the tag `+draft/bot-tools` of a `TAGMSG`, as base64
of a JSON object of at most 3000 bytes:

| `msg` | From | Fields |
| --- | --- | --- |
| `workflow` | bot, to the channel | `id`, `state`, and at the start `name`, `trigger` (the ID of the message that asked) and `features` |
| `step` | bot, to the channel | `wid`, `sid`, `type`, `state`, `tool`, `label`, `content` |
| `action` | client, to the bot | `action` (`cancel`, `approve`, `reject`, `input`), `target` (an `id`, or the `sid` of a step), `content` |

Put the last `workflow` message on the answer itself, so that both end together.

The server gives the tag only to clients with the capability. Others get the rest of the
message, or nothing if there is no rest. **Check who sends you an `action`**: the server
passes these on from anybody.

Several messages can go out in a batch, all to the same target:

```text
BATCH +1 draft/bot-tools-content-stream <id> <sid>
@batch=1;+draft/bot-tools=<first part of a long text> TAGMSG #channel
@batch=1;+draft/bot-tools=<second part> TAGMSG #channel
BATCH -1
```

`BATCH +1 draft/bot-tools-workflow <id>` holds all of a finished workflow in the same
way. IDs are 1 to 64 of the characters `a-z`, `A-Z`, `0-9`, `-`, `_`, `.`, `~` and `+`.
The server refuses a batch with more than 64 messages or 32 KiB, or with anything but
such messages, with `FAIL BATCH BOT_TOOLS_INVALID`. Other tags on the messages are left
out. A client without `batch` gets them one by one, and so does a client on a linked
server older than 1.17.
