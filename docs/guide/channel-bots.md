---
title: Bots in Channels
description: Ask for a bot in a channel, bring it in, remove it. For users, operators and authors of clients.
maturity: beta
since: '1.17'
keywords: [bot, channel, obby.world/channel-bots, offered_in, plugin]
---

# Bots in Channels <Maturity since="1.17" />

The operator of the server decides which bots a channel may have. The operators of the
channel decide whether they want them. Everybody else in the channel can ask for one.

This is for the [bots of plugins](/guide/plugins#bots-and-outbound-http-an-llm-assistant-abi-4).
A bot that connects as a client joins channels by itself.

## In the web client

Type `/bots`, or open the settings of the channel. You see the bots that are there, and
those that you could have.

- As a member, choose **Ask for it**. You can say why.
- As a channel operator, choose **Add**, **Remove** or **Refuse**.

If somebody asks, the channel operators who are online read it in the channel. A
request stays for 7 days, so that an operator can also decide later.

## With commands

| Command | Who | What it does |
| --- | --- | --- |
| `CHANNEL #chan BOT` | members | list the bots |
| `CHANNEL #chan BOT ASK <nick> [:<why>]` | members | ask for a bot, with up to 200 characters |
| `CHANNEL #chan BOT ADD <nick>` | channel operators | bring the bot in |
| `CHANNEL #chan BOT DEL <nick>` | channel operators | remove it |
| `CHANNEL #chan BOT DENY <nick> [:<reason>]` | channel operators | refuse a request; nobody can ask for this bot for 24 hours |

Operators of the server with the privilege `accounts` can use all of them in every channel.

A bot that you bring in gets past `+i`, `+k`, `+l` and bans. If you `KICK` it, it stays
out, too. In a [registered channel](/guide/channels#channel-registration) the bot is
there again after a restart of the server. Other channels are forgotten then.

## Release a bot for channels

As the operator of the server, add `offered_in` to the bot:

```toml
[plugins.bots.llm-assistant]
nick = "helper"
channels = ["#help"]             # always there
offered_in = ["#team-*", "#dev"] # there if the channel wants it
```

`["#*"]` means every channel. Without `offered_in`, a bot is only in its `channels`. A
change takes effect after a `REHASH` and `ferrixd ctl plugin reload <plugin>`, or a
restart. If you take a channel out again, the bot does not go there any more.

::: warning A bot reads along
A plugin sees what is said to its bot. Depending on its other grants, it also sees
everything else in the channel, and may send it to another service. Release a bot only
where that is fine, and say in its `realname` what it is for.
:::

## Linked servers

Bring in a bot on the server that runs it: `CHANNEL #chan BOT` lists only the bots of
your own server. Requests reach the channel operators on the same server. Once the bot is
in the channel, it is there for everybody on all servers.

## For authors of clients

With the capabilities `obby.world/channel-bots`, `batch` and `message-tags`, a client is
told which bots there are. It need not ask each of them for its
[commands](/guide/bot-commands). ferrixd uses the
[extension of the Obby project](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/channel-bots.md).

The list comes after the connection is made, after a `JOIN`, and when something changes:

```irc
:irc.example.org BATCH +b1 obby.world/bot-list
@batch=b1;draft/bot-cmds=weather,forecast;obby.world/bot-info=eyJldmVud… :helper!~bot@bot.example.org TAGMSG *
:irc.example.org BATCH -b1
```

- `draft/bot-cmds` has the names of the commands. Without a value, the server does not
  know them; ask the bot.
- `obby.world/bot-info` is base64 of a JSON object with `event` (`add`, `update` or
  `remove`), `nick`, `realname`, `channels`, `scope`, `online` and the complete
  `commands`. It is only there for the bots of this server's plugins, for those that
  went away, and if it fits.

A client is told of the bots in its own channels, and of those with commands for private
messages. `channels` has only channels that the client is in, and never anonymous ones.

If a bot answers a message, it can say which one with the tag `+obby.world/invoked-by`
and the ID of the message. The server passes it on unchanged.

The answers of `CHANNEL … BOT` are standard replies:

| Reply | Meaning |
| --- | --- |
| `NOTE CHANNEL BOT <#chan> <nick> <state> [<who>] :<text>` | one bot: `PRESENT`, `OFFERED`, `REQUESTED` or `DENIED` |
| `NOTE CHANNEL BOT_END <#chan>` | end of the list |
| `NOTE CHANNEL BOT_REQUESTED <#chan> <nick> <who> :<why>` | somebody asks, sent to the channel operators |
| `NOTE CHANNEL BOT_ASKED`, `BOT_ADDED`, `BOT_REMOVED`, `BOT_DENIED` | it is done |

The [errors](/reference/commands) of `CHANNEL` that begin with `BOT_` say why not.
