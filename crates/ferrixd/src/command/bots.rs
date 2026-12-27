//! `CHANNEL <#channel> BOT …`: the bots of plugins that a channel may have.

use super::*;
use crate::bot::{BotCommand, Offer};
use crate::botlist::{self, MAX_MESSAGE, NoRequest, Request};

const COMMAND: &str = "CHANNEL";

impl Session {
    /// - `BOT [LIST]`: the bots the server's operator released for this
    ///   channel, for its members
    /// - `BOT ASK <nick> [:<why>]`: ask the channel's operators for one
    /// - `BOT ADD <nick>`, `BOT DEL <nick>`: bring it in, or out again
    /// - `BOT DENY <nick> [:<reason>]`: refuse a request
    pub(super) fn channel_bot(&mut self, name: &str, args: &[&str]) {
        let folded = self.server.fold(name);
        let oper = self.may(Privilege::Accounts);
        let place = self.server.find_channel(&folded).filter(|channel| {
            let d = channel.data.lock();
            oper || d.members.contains_key(&self.entry.id)
        });
        let Some(channel) = place else {
            self.fail(
                COMMAND,
                "NOT_ON_CHANNEL",
                &[name],
                "You're not on that channel",
            );
            return;
        };
        let display = channel.data.lock().name.clone();
        let op = botlist::may_manage(&self.server, &self.entry, &channel);
        let action = args
            .first()
            .map_or_else(|| "LIST".to_owned(), |a| a.to_ascii_uppercase());
        match (action.as_str(), args.get(1)) {
            ("LIST", _) => return self.list_channel_bots(&folded, &display, op),
            ("ADD" | "DEL" | "DENY" | "ASK", None) => return self.need_more_params(COMMAND),
            ("ADD" | "DEL" | "DENY", _) if !op => {
                self.fail(
                    COMMAND,
                    "OPERATOR_REQUIRED",
                    &[&display],
                    "Only operators of the channel can do this",
                );
                return;
            }
            ("ADD" | "DEL" | "DENY" | "ASK", Some(_)) => {}
            (other, _) => {
                self.fail(
                    COMMAND,
                    "UNKNOWN_SUBCOMMAND",
                    &["BOT", other],
                    "Unknown subcommand (LIST, ASK, ADD, DEL, DENY)",
                );
                return;
            }
        }
        let wanted = args.get(1).map(|n| self.server.fold(n)).unwrap_or_default();
        let offer = self
            .channel_offers(&folded)
            .into_iter()
            .find(|o| self.server.fold(&o.nick) == wanted);
        let Some(offer) = offer else {
            self.fail(
                COMMAND,
                "BOT_NOT_OFFERED",
                &[&display, args.get(1).copied().unwrap_or("*")],
                "There is no such bot for this channel",
            );
            return;
        };
        let words = [display.as_str(), offer.nick.as_str()];
        let there = self.is_there(&offer, &folded);
        let text = args.get(2).copied().unwrap_or_default();
        match action.as_str() {
            "DENY" => self.deny_channel_bot(&folded, &words, &offer.plugin, text),
            "DEL" if !there => self.fail(
                COMMAND,
                "BOT_NOT_THERE",
                &words,
                "The bot is not in the channel",
            ),
            "ADD" | "ASK" if there => self.fail(
                COMMAND,
                "BOT_ALREADY_THERE",
                &words,
                "The bot is in the channel already",
            ),
            "ASK" => self.ask_for_channel_bot(&folded, &words, &offer.plugin, text),
            _ => {
                let command = BotCommand::Fetch {
                    channel,
                    asker: self.entry.clone(),
                    bring: action == "ADD",
                };
                if !self.server.bots.send(&offer.plugin, command) {
                    self.fail(
                        COMMAND,
                        "BOT_OFFLINE",
                        &words,
                        "The bot is not online; try again later",
                    );
                }
            }
        }
    }

    fn is_there(&self, offer: &Offer, folded: &str) -> bool {
        offer
            .id
            .and_then(|id| self.server.client_by_id(id))
            .is_some_and(|bot| bot.data.lock().channels.contains(folded))
    }

    /// The bots for this channel: the released ones, and those that are still
    /// there from when they were, so that they can be taken out.
    fn channel_offers(&self, folded: &str) -> Vec<Offer> {
        let added = self.server.bot_lists.record(folded).added;
        let mut offers = self.server.bots.offers(&self.server);
        offers.retain(|o| {
            o.is_for(folded, &self.server)
                || (added.contains(&o.plugin) && self.is_there(o, folded))
        });
        offers
    }

    fn list_channel_bots(&self, folded: &str, display: &str, op: bool) {
        let record = self.server.bot_lists.record(folded);
        for offer in self.channel_offers(folded) {
            let request = record.requests.iter().find(|r| r.plugin == offer.plugin);
            let mut words = vec![display, offer.nick.as_str()];
            let mut text = offer.realname.as_str();
            let by;
            match request {
                _ if self.is_there(&offer, folded) => words.push("PRESENT"),
                Some(request) if request.denied => words.push("DENIED"),
                Some(request) => {
                    words.push("REQUESTED");
                    // Who asked, and why, is for those who decide.
                    if op {
                        by = self.shown_requester(folded, request);
                        words.push(&by);
                        text = request.message.as_str();
                    }
                }
                None => words.push("OFFERED"),
            }
            self.note(COMMAND, "BOT", &words, text);
        }
        self.note(COMMAND, "BOT_END", &[display], "End of the list of bots");
    }

    /// The nick of who asked; not in a channel that hides its members.
    fn shown_requester(&self, folded: &str, request: &Request) -> String {
        let hidden = self
            .server
            .find_channel(folded)
            .is_some_and(|c| channel_hides_members(&c));
        if hidden { "*" } else { &request.by }.to_owned()
    }

    fn ask_for_channel_bot(&self, folded: &str, words: &[&str], plugin: &str, message: &str) {
        let request = Request {
            plugin: plugin.to_owned(),
            by: self.entry.nick(),
            message: message.chars().take(MAX_MESSAGE).collect(),
            at: state::now_unix(),
            denied: false,
        };
        let asked = self
            .server
            .bot_lists
            .change(&self.server, folded, |r| r.ask(request.clone()));
        match asked {
            Ok(()) => {
                let by = self.shown_requester(folded, &request);
                let told: Vec<&str> = words.iter().copied().chain([by.as_str()]).collect();
                for op in self.server.channel_operators(folded) {
                    let text = &request.message;
                    botlist::reply(&self.server, &op, "NOTE", "BOT_REQUESTED", &told, text);
                }
                self.note(
                    COMMAND,
                    "BOT_ASKED",
                    words,
                    "The operators of the channel can add it within 7 days",
                );
            }
            Err(NoRequest::Waiting) => self.fail(
                COMMAND,
                "BOT_ALREADY_REQUESTED",
                words,
                "Somebody has asked for this bot already",
            ),
            Err(NoRequest::Denied(seconds)) => self.fail(
                COMMAND,
                "BOT_REQUEST_DENIED",
                words,
                &format!(
                    "An operator said no; you can ask again in {} hour(s)",
                    seconds.div_ceil(3600)
                ),
            ),
        }
    }

    fn deny_channel_bot(&self, folded: &str, words: &[&str], plugin: &str, reason: &str) {
        let request = self
            .server
            .bot_lists
            .change(&self.server, folded, |r| r.deny(plugin, state::now_unix()));
        let Some(request) = request else {
            self.fail(
                COMMAND,
                "BOT_NOT_REQUESTED",
                words,
                "Nobody has asked for this bot",
            );
            return;
        };
        if let Some(asker) = botlist::requester(&self.server, folded, &request)
            && asker.id != self.entry.id
        {
            let reason = if reason.is_empty() {
                "An operator of the channel said no"
            } else {
                reason
            };
            botlist::reply(&self.server, &asker, "NOTE", "BOT_DENIED", words, reason);
        }
        self.note(COMMAND, "BOT_DENIED", words, "The request is refused");
    }
}
