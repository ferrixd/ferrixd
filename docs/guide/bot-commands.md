---
title: Bot Commands
description: Commands of bots that clients can complete and check, for users and for authors of bots.
maturity: beta
since: '1.17'
keywords: [bot, commands, slash commands, draft/bot-cmds, plugin]
---

# Bot Commands <Maturity since="1.17" />

A bot can say which commands it has. Your client then completes them as you type,
shows their options, and checks what you enter before it is sent.

ferrixd uses the extension `draft/bot-cmds` of the
[Obby project](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/bot-tools-and-workflow.md).
Its name says draft, but it is not an IRCv3 draft. There is nothing to turn on.

## Using them

In the web client, type `/` in a channel with a bot, or in a conversation with one:

```text
/weather Berlin
/weather city:"New York" unit:kelvin
```

Values can stand in the order of the options, or behind their names. Tab
completes commands, options and choices.

- The client's own commands come first. If a bot has one of the same name, or two
  bots have the same command, name the bot: `/weather@helper`.
- The same goes for names that people type passwords after, such as `/identify`. So
  no bot gets a password that was meant for somebody else.
- **Everybody in the channel sees a public call** and its answer. A command that is
  only for you says *only you see this*.
- The description of a command comes from the bot. The list names the bot, and says
  so if it is not marked as one (user mode `+B`).

Commands do not work in an
[encrypted conversation](/guide/encryption#end-to-end-encryption-of-messages): a bot could
not read them, and the web client does not send them unencrypted.

Calls are not kept in the [message history](/guide/history). The answers are
ordinary messages and are kept like any other.

## Offering commands from a plugin

The bot of a [plugin](/guide/plugins) calls `bot_commands` with its list, and gets
each call in the hook `ferrix_on_bot_command`. The server answers questions for the
list, and refuses calls with a wrong name, wrong options or without the needed
rights. The [plugin reference](/reference/plugin-abi#bot-pseudo-client-abi-4)
has the format.

## Offering commands from any other bot

A bot that connects as a client does this itself, with `TAGMSG` and the capabilities
`message-tags`, `batch` and `draft/bot-cmds`:

| Tag | From | Meaning |
| --- | --- | --- |
| `+draft/bot-cmds-query` | client | which commands are there? To a channel or to a bot |
| `+draft/bot-cmds` | bot | the answer, to the one who asked: base64 of the JSON list |
| `+draft/bot-cmds-changed` | bot | the list has changed; ask again |
| `+draft/bot-cmd` | client | a call: base64 of `{"name","options","bot","channel"}` |
| `+draft/bot-cmd-error` | bot | on a `NOTICE` to the caller: `INVALID_COMMAND`, `INVALID_OPTIONS`, `BAD_CONTEXT` or `NOT_PERMITTED` |

Answer with `+reply` and the message ID of the call. **Check every call yourself**:
the server passes these tags on as they are, and a client can send anything.

A list that does not fit in one message goes out in a batch to one user:

```text
BATCH +1 draft/bot-cmds alice
@batch=1;+draft/bot-cmds=<first part> TAGMSG alice
@batch=1;+draft/bot-cmds=<second part> TAGMSG alice
BATCH -1
```

The parts are cut from one base64 text. The server refuses a batch with more than 64
messages or 32 KiB, or with anything else in it, with `FAIL BATCH BOT_CMDS_INVALID`.
On its way to a user on a linked server, a batch needs ferrixd 1.17 on both sides.

## What ferrixd does not do

- Calls are not turned into `!command` messages for old bots.
- Only the ranks `voice` and `op` exist in `requires`, because ferrixd has no others.
