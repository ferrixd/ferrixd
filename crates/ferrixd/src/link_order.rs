//! Servers whose links deliver one line at a time, in an order a seed picks.
//!
//! What crosses on a link, and what overtakes what on another, depends on the
//! network's timing. Real sockets show few of the orders, and not the same
//! ones again. Here one seed is one order.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;

use super::*;
use crate::casemap::CaseMapping;
use crate::session::Session;
use crate::state::{ClientEntry, MailboxRx, ServerInfo, TEST_CLOCK};

/// A small generator (xorshift): the same seed gives the same order.
struct Order(u64);

impl Order {
    fn new(seed: u64) -> Self {
        Self((seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from((self.0 >> 16) % n as u64).unwrap()
    }
}

/// A user on one of the servers, and the lines they are going to send.
struct User {
    session: Session,
    mailbox: MailboxRx,
    lines: Vec<&'static str>,
}

/// One direction of a link.
struct Wire {
    from: usize,
    to: usize,
    lines: mpsc::Receiver<Bytes>,
}

struct Net {
    servers: Vec<Arc<Server>>,
    wires: Vec<Wire>,
    users: Vec<User>,
    order: Order,
    /// What happened, in order.
    log: Vec<String>,
}

impl Net {
    /// A chain of `n` servers, `10A`, `20B`, …, that have linked.
    async fn chain(n: usize, seed: u64) -> Self {
        TEST_CLOCK.set(Some(1_000));
        let servers: Vec<_> = (0..n).map(server).collect();
        let mut net = Self {
            servers,
            wires: Vec::new(),
            users: Vec::new(),
            order: Order::new(seed),
            log: Vec::new(),
        };
        for a in 1..n {
            net.link(a - 1, a).await;
        }
        net
    }

    /// Two pairs of servers that have linked, but not with each other.
    async fn halves(seed: u64) -> Self {
        let mut net = Self::chain(0, seed).await;
        net.servers = (0..4).map(server).collect();
        net.link(0, 1).await;
        net.link(2, 3).await;
        net
    }

    async fn link(&mut self, a: usize, b: usize) {
        self.connect(a, b);
        self.settle().await;
    }

    /// Two servers link, and their bursts are on the way.
    fn connect(&mut self, a: usize, b: usize) {
        let mut links = Vec::new();
        for (from, to) in [(a, b), (b, a)] {
            let (tx, lines) = mpsc::channel(1024);
            let peer = &self.servers[to].info;
            let link = LinkHandle::new(peer.sid.clone(), peer.name.clone(), String::new(), tx);
            self.servers[from].try_register_link(link.clone()).unwrap();
            links.push(link);
            self.wires.push(Wire { from, to, lines });
        }
        for ((from, to), link) in [(a, b), (b, a)].into_iter().zip(links) {
            self.servers[from].announce_link_to_others(&link);
            self.servers[from].burst_to_peer(&self.servers[to].info.sid);
        }
    }

    /// Everything on its way arrives.
    async fn settle(&mut self) {
        while self.deliver().await {}
    }

    /// The next line of some link arrives. Whether there was one.
    async fn deliver(&mut self) -> bool {
        let waiting: Vec<usize> = (0..self.wires.len())
            .filter(|&w| !self.wires[w].lines.is_empty())
            .collect();
        if waiting.is_empty() {
            return false;
        }
        let wire = &mut self.wires[waiting[self.order.below(waiting.len())]];
        let line = wire.lines.try_recv().unwrap();
        self.log.push(format!(
            "s{} <- s{}: {}",
            wire.to,
            wire.from,
            String::from_utf8_lossy(&line).trim()
        ));
        let mut reader = FramedRead::new(&line[..], IrcCodec::new(LINK_MAX_LINE));
        let from = self.servers[wire.from].info.sid.clone();
        let stop = tokio::sync::Notify::new();
        read_loop(&mut reader, &from, &self.servers[wire.to], &stop)
            .await
            .unwrap();
        true
    }

    /// `nick` on server `on`, logged in as `account`, is going to send `lines`.
    fn user(&mut self, on: usize, nick: &str, account: Option<&str>, lines: &[&'static str]) {
        let server = &self.servers[on];
        let (entry, mailbox) =
            ClientEntry::new(self.users.len() as u64 + 1, "127.0.0.1".to_owned(), 4096);
        {
            let mut d = entry.data.lock();
            d.nick = nick.to_owned();
            d.user = nick.to_owned();
            d.host = "h".to_owned();
            d.registered = true;
            d.account = account.map(str::to_owned);
        }
        assert!(server.claim_nick(&server.fold(nick), &entry));
        server.introduce_local(&entry);
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
        let mut session = Session::new(server.clone(), entry, addr, None);
        session.registered = true;
        self.users.push(User {
            session,
            mailbox,
            lines: lines.iter().rev().copied().collect(),
        });
    }

    /// The user number `user` is going to send `lines`, too.
    fn send(&mut self, user: usize, lines: &[&'static str]) {
        self.users[user]
            .lines
            .splice(0..0, lines.iter().rev().copied());
    }

    /// Users send their lines, links deliver theirs and time passes, all in
    /// the order the seed picks, until nothing is left.
    async fn run(&mut self) {
        self.run_users().await;
        self.settle().await;
    }

    /// [`Self::run`], but only until the users have sent their lines.
    async fn run_users(&mut self) {
        loop {
            let busy: Vec<usize> = (0..self.users.len())
                .filter(|&u| !self.users[u].lines.is_empty())
                .collect();
            if busy.is_empty() {
                return;
            }
            match self.order.below(4 + busy.len()) {
                0 => self.tick(),
                1..=3 => {
                    self.deliver().await;
                }
                n => self.act(busy[n - 4]),
            }
        }
    }

    /// The user number `user` sends the next of their lines.
    fn act(&mut self, user: usize) {
        let user = &mut self.users[user];
        let line = user.lines.pop().unwrap();
        self.log
            .push(format!("{}: {line}", user.session.entry.nick()));
        if let Some(channel) = line.strip_prefix("REGISTER ") {
            // Without the account's password, which takes time.
            let account = user.session.entry.data.lock().account.clone();
            let server = &user.session.server;
            assert!(server.register_channel(channel, &account.unwrap()));
            return;
        }
        let msg = Message::parse_with(line.as_bytes(), &LINK_LIMITS).unwrap();
        crate::command::dispatch(&mut user.session, &msg);
        while user.mailbox.try_recv().is_ok() {}
    }

    /// A second goes by.
    fn tick(&mut self) {
        TEST_CLOCK.set(TEST_CLOCK.get().map(|now| now + 1));
    }

    /// What a server says `channel` is like.
    fn channel(&self, on: usize, channel: &str) -> String {
        let server = &self.servers[on];
        let Some(channel) = server.find_channel(channel) else {
            return "none".to_owned();
        };
        let d = channel.data.lock();
        let list = |of: &[crate::state::Ban]| -> BTreeSet<String> {
            of.iter().map(|ban| ban.mask.clone()).collect()
        };
        let member = |uid: String, prefix: MemberPrefix| {
            format!(
                "{}{}{uid}",
                if prefix.op { "@" } else { "" },
                if prefix.voice { "+" } else { "" }
            )
        };
        let here = d
            .members
            .iter()
            .map(|(id, m)| member(server.local_uid(*id), m.prefix));
        let there = d
            .remote_members
            .iter()
            .map(|(uid, m)| member(uid.clone(), m.prefix));
        format!(
            "modes={:?} b={:?} e={:?} I={:?} topic={:?} ts={} members={:?}",
            d.modes.render(true),
            list(&d.bans),
            list(&d.exceptions),
            list(&d.invex),
            d.topic.as_ref().map(|t| &t.text),
            d.created_at,
            here.chain(there).collect::<BTreeSet<_>>(),
        )
    }

    /// What all servers say of `channel`. They have to say the same.
    fn agreed(&self, channel: &str) -> String {
        let views: Vec<String> = (0..self.servers.len())
            .map(|s| self.channel(s, channel))
            .collect();
        assert!(
            views.windows(2).all(|two| two[0] == two[1]),
            "the servers disagree:\n{}\n{}",
            views.join("\n"),
            self.story()
        );
        views.into_iter().next().unwrap()
    }

    fn story(&self) -> String {
        self.log.join("\n")
    }
}

fn server(n: usize) -> Arc<Server> {
    Server::new(ServerInfo {
        name: format!("s{n}.test"),
        sid: format!("{}0{}", n + 1, char::from(b'A' + u8::try_from(n).unwrap())),
        network: "n".to_owned(),
        description: "test server".into(),
        icon: None,
        version: "v".to_owned(),
        created: "c".to_owned(),
        casemapping: CaseMapping::Ascii,
        chantypes: "#&".to_owned(),
        motd: Vec::new(),
        history_len: 10,
        history_max_targets: 1000,
        max_channels: 50,
        cloak_key: None,
        sts: None,
    })
}

/// Somebody joins a registered channel far away while its founder sets it up
/// and leaves. What the founder has set stays, everywhere, and in the
/// registration.
#[tokio::test]
async fn a_registered_channel_keeps_what_was_set_while_somebody_joined() {
    for seed in 0..2000 {
        let mut net = Net::chain(3, seed).await;
        net.user(0, "alice", Some("alice"), &["JOIN #reg", "REGISTER #reg"]);
        net.run_users().await;
        net.send(
            0,
            &[
                "TOPIC #reg :kept",
                "MODE #reg +sm-nt",
                "MODE #reg +b mallory!*@*",
                "PART #reg",
            ],
        );
        net.user(2, "carol", None, &["JOIN #reg"]);
        net.run().await;
        let got = net.agreed("#reg");
        for set in [
            r#"modes=("+ms", []) b={"mallory!*@*"} e={}"#,
            r#"topic=Some("kept")"#,
            "30C2",
        ] {
            assert!(got.contains(set), "no {set}: {got}\n{}", net.story());
        }
        let saved = net.servers[0].channel_registration("#reg").unwrap();
        let flags = crate::chanreg::MODE_SECRET | crate::chanreg::MODE_MODERATED;
        assert_eq!(saved.mode_flags, flags, "{}", net.story());
        assert_eq!(saved.lists.bans.len(), 1, "{}", net.story());
        assert_eq!(saved.topic_text.as_deref(), Some("kept"));
    }
}

/// Two servers make a channel at the same time, and each gets a topic. The
/// older channel stays, everywhere with the same topic.
#[tokio::test]
async fn two_new_channels_with_a_topic_each_become_one() {
    for seed in 0..200 {
        for (set_first, dropped) in [(0, false), (1, false), (0, true), (1, true)] {
            let mut net = Net::chain(3, seed).await;
            net.user(0, "alice", None, &["JOIN #c", "TOPIC #c :older"]);
            net.user(2, "carol", None, &["JOIN #c", "TOPIC #c :younger"]);
            for user in [0, 1, set_first, 1 - set_first] {
                net.act(user);
                net.tick();
            }
            if dropped {
                net.send(0, &["PART #c"]);
            }
            net.run().await;
            let got = net.agreed("#c");
            assert!(got.contains("ts=1000 "), "{got}\n{}", net.story());
            assert!(got.contains("topic=Some("), "{got}\n{}", net.story());
        }
    }
}

/// Whatever users do to a channel at the same time, all servers hold the same
/// of it in the end.
async fn servers_agree(registered: bool) {
    const DO: [&str; 15] = [
        "TOPIC #reg :one",
        "TOPIC #reg :two",
        "TOPIC #reg :",
        "JOIN #reg",
        "JOIN #reg",
        "JOIN #reg",
        "PART #reg",
        "PART #reg",
        "MODE #reg +sm-nt",
        "MODE #reg -sm+nt",
        "MODE #reg -t",
        "MODE #reg +lk 5 key",
        "MODE #reg -k *",
        "MODE #reg +b mallory!*@*",
        "MODE #reg -b mallory!*@*",
    ];
    for seed in 0..1500 {
        let mut net = Net::chain(3, seed).await;
        net.user(0, "alice", Some("alice"), &["JOIN #reg"]);
        net.run_users().await;
        if registered {
            net.send(0, &["REGISTER #reg"]);
        }
        net.user(1, "bob", None, &[]);
        net.user(2, "carol", None, &[]);
        for user in 0..3 {
            let lines: Vec<_> = (0..6).map(|_| DO[net.order.below(DO.len())]).collect();
            net.send(user, &lines);
        }
        net.run().await;
        net.agreed("#reg");
    }
}

#[tokio::test]
async fn servers_agree_on_a_channel_whatever_overtakes_what() {
    servers_agree(false).await;
}

#[tokio::test]
async fn servers_agree_on_a_registered_channel_whatever_overtakes_what() {
    servers_agree(true).await;
}

/// Two halves of a network link while users are at it. What each half had is
/// merged, and all servers hold the same in the end.
#[tokio::test]
async fn servers_agree_on_a_topic_after_a_netjoin_whatever_overtakes_what() {
    const DO: [&str; 5] = [
        "TOPIC #c :one",
        "TOPIC #c :two",
        "TOPIC #c :",
        "TOPIC #c :three",
        "PART #c",
    ];
    for seed in 0..1500 {
        let mut net = Net::halves(seed).await;
        for (on, nick) in ["alice", "bob", "carol", "dave"].into_iter().enumerate() {
            net.user(on, nick, None, &["JOIN #c"]);
        }
        for user in 0..4 {
            let lines: Vec<_> = (0..2).map(|_| DO[net.order.below(4)]).collect();
            net.send(user, &lines);
        }
        net.run().await;
        for user in 0..4 {
            let lines: Vec<_> = (0..3).map(|_| DO[net.order.below(DO.len())]).collect();
            net.send(user, &lines);
        }
        net.connect(1, 2);
        net.run().await;
        net.agreed("#c");
    }
}
