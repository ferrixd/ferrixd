//! The mailbox for end-to-end encryption handshakes (`KEYS SEND`, `KEYS
//! MAIL`, `KEYS ACK`).
//!
//! A device that starts to encrypt to others sends each of them an MLS
//! `Welcome`. The recipients may be offline, so the server keeps it until the
//! device fetched and acknowledged it. One entry can be for many devices:
//! its content is stored once.
//!
//! Every server of the network holds every entry (`SKMAIL`, `SKDATA`,
//! `SKACK`), because an account may log in anywhere. The server cannot read
//! an entry; it knows who sent it, for which devices, when, and its size.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use dashmap::DashMap;
use parking_lot::Mutex;

/// An entry nobody fetched is deleted after this time.
pub const MAIL_TTL_MS: u64 = 30 * 24 * 3600 * 1000;

/// Entries one device may have waiting. When a new one comes, the oldest of
/// the sender that has the most is dropped: a flood of one account cannot
/// push out what others sent.
pub const MAX_PER_DEVICE: usize = 256;

/// Bytes all entries together may take. When there are more, the oldest of the
/// sender whose entries take the most are dropped, for the same reason.
pub const MAX_TOTAL: usize = 128 * 1024 * 1024;

/// Devices one entry may be for.
pub const MAX_RECIPIENTS: usize = 200;

/// How long an entry that arrives over a link may take to be complete.
const PARTIAL_TTL_MS: u64 = 5 * 60 * 1000;

/// Entries that may be arriving at once.
const MAX_PARTIAL: usize = 256;

/// Ids of entries seen here, so that a copy from another link is not taken
/// for a new one.
const MAX_SEEN: usize = 50_000;

/// One device: (folded account, device id).
pub type Device = (String, String);

/// One stored entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    /// Network-wide id.
    pub id: String,
    /// When it was sent (epoch ms).
    pub time_ms: u64,
    /// The folded account that sent it.
    pub sender: String,
    /// The content (base64url), opaque to the server.
    pub content: Arc<str>,
}

#[derive(Debug)]
struct Entry {
    mail: Mail,
    /// The devices that have not acknowledged it yet.
    waiting: HashSet<Device>,
}

/// An entry that arrives over a link in pieces.
#[derive(Debug)]
struct Partial {
    started_ms: u64,
    mail: Mail,
    recipients: Vec<Device>,
    content: String,
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<String, Entry>,
    /// Per device, its entries oldest first: (time, id).
    boxes: HashMap<Device, BTreeMap<(u64, String), String>>,
    /// All entries oldest first.
    order: BTreeSet<(u64, String)>,
    bytes: usize,
    senders: HashMap<String, Sent>,
    /// By link and id: what a dead link began does not stop another copy.
    partial: HashMap<(String, String), Partial>,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
}

/// The entries of one sender.
#[derive(Debug, Default)]
struct Sent {
    /// Oldest first.
    order: BTreeSet<(u64, String)>,
    bytes: usize,
}

/// What storing an entry led to.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stored {
    /// The devices that have it waiting now.
    pub recipients: Vec<Device>,
    /// What was dropped to make room: (id, device), or a whole entry.
    pub dropped: Vec<(String, Option<Device>)>,
}

/// The mailbox of every device.
#[derive(Debug, Default)]
pub struct Mailbox {
    state: Mutex<State>,
    /// The users that fetch the mail of a device: told when more comes.
    listeners: DashMap<Device, HashSet<u64>>,
}

impl State {
    /// Whether an entry was here before. `seen` alone is not enough: it is
    /// bounded, and an entry can wait longer than its id is in there.
    fn knows(&self, id: &str) -> bool {
        self.seen.contains(id) || self.entries.contains_key(id)
    }

    fn note_seen(&mut self, id: &str) {
        if self.seen.insert(id.to_owned()) {
            self.seen_order.push_back(id.to_owned());
            while self.seen_order.len() > MAX_SEEN {
                if let Some(old) = self.seen_order.pop_front() {
                    self.seen.remove(&old);
                }
            }
        }
    }

    /// `device` no longer waits for `id`. Deletes the entry with its last
    /// recipient. Returns whether the device was waiting for it.
    fn settle(&mut self, id: &str, device: &Device) -> bool {
        let Some(entry) = self.entries.get_mut(id) else {
            return false;
        };
        if !entry.waiting.remove(device) {
            return false;
        }
        let key = (entry.mail.time_ms, id.to_owned());
        let done = entry.waiting.is_empty();
        if let Some(held) = self.boxes.get_mut(device) {
            held.remove(&key);
            if held.is_empty() {
                self.boxes.remove(device);
            }
        }
        if done {
            self.forget(id);
        }
        true
    }

    /// Delete an entry for all of its recipients.
    fn forget(&mut self, id: &str) {
        let Some(entry) = self.entries.remove(id) else {
            return;
        };
        let key = (entry.mail.time_ms, id.to_owned());
        self.order.remove(&key);
        self.bytes = self.bytes.saturating_sub(entry.mail.content.len());
        if let Some(sent) = self.senders.get_mut(&entry.mail.sender) {
            sent.order.remove(&key);
            sent.bytes = sent.bytes.saturating_sub(entry.mail.content.len());
            if sent.order.is_empty() {
                self.senders.remove(&entry.mail.sender);
            }
        }
        for device in &entry.waiting {
            if let Some(held) = self.boxes.get_mut(device) {
                held.remove(&key);
                if held.is_empty() {
                    self.boxes.remove(device);
                }
            }
        }
    }

    /// The entry to drop from a full box: the oldest of the sender with the
    /// most entries in it.
    fn victim(&self, device: &Device) -> Option<String> {
        let held = self.boxes.get(device)?;
        let mut per_sender: HashMap<&str, usize> = HashMap::new();
        for sender in held.values() {
            *per_sender.entry(sender).or_default() += 1;
        }
        let most = per_sender.values().copied().max()?;
        held.iter()
            .find(|(_, sender)| per_sender.get(sender.as_str()) == Some(&most))
            .map(|((_, id), _)| id.clone())
    }

    /// The entry to drop so that `new` has room: the oldest of the sender whose
    /// entries take the most, with `new` counted (of several, the one with the
    /// oldest entry, so that linked servers drop the same).
    fn oldest_of_the_biggest(&self, new: &Mail) -> Option<String> {
        let (_, Reverse((_, id))) = self
            .senders
            .iter()
            .filter_map(|(sender, sent)| {
                let more = if *sender == new.sender {
                    new.content.len()
                } else {
                    0
                };
                Some((sent.bytes + more, Reverse(sent.order.first()?)))
            })
            .max()?;
        Some(id.clone())
    }

    fn store(&mut self, mail: Mail, recipients: Vec<Device>) -> Stored {
        let mut out = Stored::default();
        self.note_seen(&mail.id);
        let recipients: HashSet<Device> = recipients.into_iter().take(MAX_RECIPIENTS).collect();
        if recipients.is_empty() {
            return out;
        }
        for device in &recipients {
            while self.boxes.get(device).map_or(0, BTreeMap::len) >= MAX_PER_DEVICE {
                let Some(id) = self.victim(device) else { break };
                self.settle(&id, device);
                out.dropped.push((id, Some(device.clone())));
            }
        }
        while self.bytes + mail.content.len() > MAX_TOTAL {
            let Some(id) = self.oldest_of_the_biggest(&mail) else {
                break;
            };
            self.forget(&id);
            out.dropped.push((id, None));
        }
        let key = (mail.time_ms, mail.id.clone());
        for device in &recipients {
            self.boxes
                .entry(device.clone())
                .or_default()
                .insert(key.clone(), mail.sender.clone());
        }
        out.recipients = recipients.iter().cloned().collect();
        out.recipients.sort();
        self.bytes += mail.content.len();
        let sent = self.senders.entry(mail.sender.clone()).or_default();
        sent.bytes += mail.content.len();
        sent.order.insert(key.clone());
        self.order.insert(key);
        self.entries.insert(
            mail.id.clone(),
            Entry {
                mail,
                waiting: recipients,
            },
        );
        out
    }
}

impl Mailbox {
    /// Store a complete entry (sent here, or loaded from the database).
    pub fn store(&self, mail: Mail, recipients: Vec<Device>) -> Stored {
        self.state.lock().store(mail, recipients)
    }

    /// The oldest entries waiting for `device`, up to `max_bytes` of content
    /// (at least one), and whether there are more.
    #[must_use]
    pub fn waiting(&self, device: &Device, max_bytes: usize) -> (Vec<Mail>, bool) {
        let state = self.state.lock();
        let mut out = Vec::new();
        let mut bytes = 0;
        for (_, id) in state.boxes.get(device).into_iter().flat_map(|b| b.keys()) {
            let Some(entry) = state.entries.get(id) else {
                continue;
            };
            bytes += entry.mail.content.len();
            if !out.is_empty() && bytes > max_bytes {
                return (out, true);
            }
            out.push(entry.mail.clone());
        }
        (out, false)
    }

    /// `device` has these entries. Returns those that were waiting for it.
    pub fn acknowledge(&self, device: &Device, ids: &[&str]) -> Vec<String> {
        let mut state = self.state.lock();
        ids.iter()
            .filter(|id| state.settle(id, device))
            .map(|id| (*id).to_owned())
            .collect()
    }

    /// Delete everything that waits for `device` (it was removed), or is
    /// arriving for it. Returns the ids of the former.
    pub fn forget_device(&self, device: &Device) -> Vec<String> {
        let mut state = self.state.lock();
        let ids: Vec<String> = state
            .boxes
            .get(device)
            .into_iter()
            .flat_map(|b| b.keys().map(|(_, id)| id.clone()))
            .collect();
        for id in &ids {
            state.settle(id, device);
        }
        state.partial.retain(|_, partial| {
            partial.recipients.retain(|d| d != device);
            !partial.recipients.is_empty()
        });
        ids
    }

    /// Delete entries older than [`MAIL_TTL_MS`] and what never arrived
    /// completely. Returns the ids of the deleted entries.
    pub fn expire(&self, now_ms: u64) -> Vec<String> {
        let mut state = self.state.lock();
        state
            .partial
            .retain(|_, p| now_ms.saturating_sub(p.started_ms) < PARTIAL_TTL_MS);
        let old: Vec<String> = state
            .order
            .iter()
            .take_while(|(time, _)| now_ms.saturating_sub(*time) > MAIL_TTL_MS)
            .map(|(_, id)| id.clone())
            .collect();
        for id in &old {
            state.forget(id);
        }
        old
    }

    /// An entry begins to arrive from link `origin`; called again before its
    /// first piece, it has more recipients. `false` if it is known here
    /// already, or too much is arriving: its pieces are then ignored.
    pub fn begin(&self, origin: &str, mail: Mail, recipients: Vec<Device>, now_ms: u64) -> bool {
        let mut state = self.state.lock();
        if state.knows(&mail.id) || recipients.is_empty() || recipients.len() > MAX_RECIPIENTS {
            return false;
        }
        let key = (origin.to_owned(), mail.id.clone());
        if let Some(partial) = state.partial.get_mut(&key)
            && partial.content.is_empty()
        {
            for device in recipients {
                if partial.recipients.len() < MAX_RECIPIENTS
                    && !partial.recipients.contains(&device)
                {
                    partial.recipients.push(device);
                }
            }
            return true;
        }
        // (One that starts again takes the place it has.)
        if state.partial.len() >= MAX_PARTIAL && !state.partial.contains_key(&key) {
            return false;
        }
        state.partial.insert(
            key,
            Partial {
                started_ms: now_ms,
                mail,
                recipients,
                content: String::new(),
            },
        );
        true
    }

    /// The next piece of an entry that is arriving from `origin`. Returns what
    /// storing it led to, once the `last` piece is here.
    pub fn piece(&self, origin: &str, id: &str, piece: &str, last: bool) -> Option<Stored> {
        let mut state = self.state.lock();
        let key = (origin.to_owned(), id.to_owned());
        let partial = state.partial.get_mut(&key)?;
        if !crate::e2ee::is_base64url(piece)
            || partial.content.len() + piece.len() > crate::e2ee::MAX_UPLOAD
        {
            state.partial.remove(&key);
            return None;
        }
        partial.content.push_str(piece);
        if !last {
            return None;
        }
        let partial = state.partial.remove(&key)?;
        if state.knows(id) {
            return None;
        }
        let mail = Mail {
            content: partial.content.into(),
            ..partial.mail
        };
        Some(state.store(mail, partial.recipients))
    }

    /// One stored entry with the devices still waiting for it.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<(Mail, Vec<Device>)> {
        let state = self.state.lock();
        state.entries.get(id).map(|e| {
            let mut waiting: Vec<Device> = e.waiting.iter().cloned().collect();
            waiting.sort();
            (e.mail.clone(), waiting)
        })
    }

    /// The newest entries with at most `max_bytes` of content together,
    /// oldest first: for the burst to a new link. Every sender has the same
    /// share, so that one who sent much does not leave out the others.
    #[must_use]
    pub fn newest(&self, max_bytes: usize) -> Vec<(Mail, Vec<Device>)> {
        let ids: BTreeSet<(u64, String)> = {
            let state = self.state.lock();
            // By how much their sender sent since: (that, size, key).
            let mut all: Vec<(usize, usize, &(u64, String))> = Vec::new();
            for sent in state.senders.values() {
                let mut since = 0;
                all.extend(sent.order.iter().rev().map(|key| {
                    let size = state
                        .entries
                        .get(&key.1)
                        .map_or(0, |e| e.mail.content.len());
                    since += size;
                    (since, size, key)
                }));
            }
            all.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.2.cmp(a.2)));
            let mut bytes = 0;
            all.into_iter()
                .take_while(|(_, size, _)| {
                    bytes += size;
                    bytes <= max_bytes
                })
                .map(|(.., key)| key.clone())
                .collect()
        };
        ids.iter().filter_map(|(_, id)| self.get(id)).collect()
    }

    /// Whether an entry was stored here before and `device` is done with it.
    #[must_use]
    pub fn settled(&self, id: &str, device: &Device) -> bool {
        let state = self.state.lock();
        state.seen.contains(id)
            && !state
                .entries
                .get(id)
                .is_some_and(|e| e.waiting.contains(device))
    }

    /// Tell user `id` from now on when `device` gets mail.
    pub fn listen(&self, id: u64, device: Device) {
        self.listeners.entry(device).or_default().insert(id);
    }

    /// The users that listen for `device`.
    #[must_use]
    pub fn listeners(&self, device: &Device) -> Vec<u64> {
        self.listeners
            .get(device)
            .map(|l| l.iter().copied().collect())
            .unwrap_or_default()
    }

    /// A user is gone.
    pub fn forget_client(&self, id: u64) {
        self.listeners.retain(|_, users| {
            users.remove(&id);
            !users.is_empty()
        });
    }
}

/// `account/device`, as the wire and the database name a device.
#[must_use]
pub fn device_name(device: &Device) -> String {
    format!("{}/{}", device.0, device.1)
}

/// The inverse of [`device_name`]: a device id has no `/`.
#[must_use]
pub fn parse_device(name: &str) -> Option<Device> {
    let (account, device) = name.rsplit_once('/')?;
    (!account.is_empty() && crate::e2ee::valid_device(device))
        .then(|| (account.to_owned(), device.to_owned()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn device(name: &str) -> Device {
        parse_device(name).unwrap()
    }

    fn mail(id: &str, sender: &str, time_ms: u64, content: &str) -> Mail {
        Mail {
            id: id.to_owned(),
            time_ms,
            sender: sender.to_owned(),
            content: content.into(),
        }
    }

    #[test]
    fn an_entry_waits_until_every_device_acknowledged_it() {
        let mailbox = Mailbox::default();
        let (phone, laptop) = (device("bob/phone"), device("bob/laptop"));
        let stored = mailbox.store(
            mail("m1", "alice", 1, "AAAA"),
            vec![phone.clone(), laptop.clone()],
        );
        assert_eq!(stored.recipients, [laptop.clone(), phone.clone()]);
        assert_eq!(mailbox.waiting(&phone, 100).0.len(), 1);
        assert_eq!(mailbox.acknowledge(&phone, &["m1", "m9"]), ["m1"]);
        assert!(mailbox.acknowledge(&phone, &["m1"]).is_empty());
        assert!(mailbox.waiting(&phone, 100).0.is_empty());
        assert!(mailbox.settled("m1", &phone));
        assert!(!mailbox.settled("m1", &laptop));
        assert_eq!(mailbox.waiting(&laptop, 100).0.len(), 1);
        assert_eq!(mailbox.forget_device(&laptop), ["m1"]);
        assert!(mailbox.get("m1").is_none());
        assert_eq!(mailbox.state.lock().bytes, 0);
    }

    #[test]
    fn a_flood_does_not_push_out_what_others_sent() {
        let mailbox = Mailbox::default();
        let phone = device("bob/phone");
        mailbox.store(mail("alice1", "alice", 1, "AA"), vec![phone.clone()]);
        for i in 0..MAX_PER_DEVICE + 10 {
            let id = format!("mallory{i}");
            mailbox.store(
                mail(&id, "mallory", 10 + i as u64, "AA"),
                vec![phone.clone()],
            );
        }
        let (held, more) = mailbox.waiting(&phone, usize::MAX);
        assert!(!more);
        assert_eq!(held.len(), MAX_PER_DEVICE);
        assert_eq!(held[0].id, "alice1");
    }

    #[test]
    fn a_flood_of_bytes_costs_only_its_sender() {
        let mailbox = Mailbox::default();
        let phone = device("bob/phone");
        mailbox.store(mail("alice1", "alice", 1, "AA"), vec![phone.clone()]);
        let big = "A".repeat(MAX_TOTAL / 4);
        let mut dropped = Vec::new();
        for i in 0..6 {
            let to = vec![device(&format!("mallory/d{i}"))];
            let stored = mailbox.store(mail(&format!("big{i}"), "mallory", 10 + i, &big), to);
            dropped.extend(stored.dropped);
        }
        let gone = ["big0", "big1", "big2"].map(|id| (id.to_owned(), None));
        assert_eq!(dropped, gone);
        assert!(mailbox.get("alice1").is_some());
        // Nor does a new server miss what others sent.
        let burst = |max| -> Vec<String> {
            let newest = mailbox.newest(max);
            newest.into_iter().map(|(mail, _)| mail.id).collect()
        };
        assert_eq!(burst(big.len() + 2), ["alice1", "big5"]);
        assert_eq!(burst(big.len()), ["alice1"]);
        // Who sends for the first time finds room as well.
        let stored = mailbox.store(mail("carol1", "carol", 30, "AAAA"), vec![phone.clone()]);
        assert!(stored.dropped.is_empty());
        for id in ["alice1", "carol1"] {
            assert_eq!(mailbox.acknowledge(&phone, &[id]), [id]);
        }
        let state = mailbox.state.lock();
        assert_eq!(state.bytes, 3 * big.len());
        assert_eq!(state.senders.len(), 1);
        assert_eq!(state.senders["mallory"].bytes, state.bytes);
    }

    #[test]
    fn of_senders_with_as_much_the_oldest_entry_goes() {
        let mailbox = Mailbox::default();
        let part = "A".repeat(MAX_TOTAL / 8);
        for i in 0..12 {
            let to = vec![device(&format!("bob/d{i}"))];
            let stored = mailbox.store(mail(&format!("m{i}"), &format!("u{i}"), i, &part), to);
            let gone = i.checked_sub(8).map(|old| (format!("m{old}"), None));
            assert_eq!(stored.dropped, Vec::from_iter(gone));
        }
    }

    #[test]
    fn a_fetch_is_bounded_and_old_entries_expire() {
        let mailbox = Mailbox::default();
        let phone = device("bob/phone");
        for i in 0..3u64 {
            mailbox.store(
                mail(&format!("m{i}"), "alice", i, "AAAAAAAA"),
                vec![phone.clone()],
            );
        }
        let (held, more) = mailbox.waiting(&phone, 1);
        assert_eq!((held.len(), more), (1, true), "always at least one");
        let (held, more) = mailbox.waiting(&phone, 16);
        assert_eq!((held.len(), more), (2, true));
        assert_eq!(mailbox.newest(16).len(), 2);
        assert_eq!(mailbox.newest(16)[0].0.id, "m1");
        assert_eq!(mailbox.expire(MAIL_TTL_MS + 2), ["m0", "m1"]);
        assert_eq!(mailbox.waiting(&phone, 100).0.len(), 1);
    }

    #[test]
    fn an_entry_arrives_in_pieces_once() {
        let mailbox = Mailbox::default();
        let phone = device("bob/phone");
        assert!(mailbox.begin("2BB", mail("m", "a", 1, ""), vec![phone.clone()], 0));
        assert_eq!(mailbox.piece("3CC", "m", "AA", true), None, "another link");
        assert_eq!(mailbox.piece("2BB", "m", "XX", false), None);
        // The link died and is back: it starts again. Another one brings the
        // same entry, which counts once.
        for link in ["2BB", "3CC"] {
            assert!(mailbox.begin(link, mail("m", "a", 1, ""), vec![phone.clone()], 0));
            assert_eq!(mailbox.piece(link, "m", "AA", false), None);
        }
        let stored = mailbox.piece("2BB", "m", "BB", true).unwrap();
        assert_eq!(mailbox.piece("3CC", "m", "BB", true), None);
        assert_eq!(stored.recipients, std::slice::from_ref(&phone));
        assert_eq!(&*mailbox.waiting(&phone, 100).0[0].content, "AABB");
        mailbox.acknowledge(&phone, &["m"]);
        assert!(!mailbox.begin("2BB", mail("m", "a", 1, ""), vec![phone], 0));
    }

    #[test]
    fn an_entry_starts_again_also_when_no_more_may_arrive() {
        let mailbox = Mailbox::default();
        let phone = device("bob/phone");
        let begin = |id: &str| mailbox.begin("2BB", mail(id, "a", 1, ""), vec![phone.clone()], 0);
        for i in 0..MAX_PARTIAL {
            assert!(begin(&format!("m{i}")));
        }
        assert_eq!(mailbox.piece("2BB", "m0", "XX", false), None);
        // A new one has no room; one that is there takes none.
        assert!(!begin("new"));
        assert!(begin("m0"));
        assert_eq!(mailbox.state.lock().partial.len(), MAX_PARTIAL);
        assert_eq!(mailbox.piece("2BB", "m0", "AA", false), None);
        mailbox.piece("2BB", "m0", "BB", true).unwrap();
        assert_eq!(&*mailbox.waiting(&phone, 100).0[0].content, "AABB");
        assert!(begin("new"));
    }

    #[test]
    fn recipients_arrive_in_several_parts() {
        let mailbox = Mailbox::default();
        let (phone, laptop) = (device("bob/phone"), device("bob/laptop"));
        for to in [&phone, &laptop, &phone] {
            assert!(mailbox.begin("2BB", mail("m", "a", 1, ""), vec![to.clone()], 0));
        }
        let stored = mailbox.piece("2BB", "m", "AA", true).unwrap();
        assert_eq!(stored.recipients, [laptop, phone]);
    }

    #[test]
    fn nothing_arrives_for_a_device_that_was_removed_meanwhile() {
        let mailbox = Mailbox::default();
        let (phone, laptop) = (device("bob/phone"), device("bob/laptop"));
        let both = vec![phone.clone(), laptop.clone()];
        assert!(mailbox.begin("2BB", mail("both", "a", 1, ""), both, 0));
        assert!(mailbox.begin("2BB", mail("one", "a", 1, ""), vec![phone.clone()], 0));
        for id in ["both", "one"] {
            assert_eq!(mailbox.piece("2BB", id, "AA", false), None);
        }
        assert!(mailbox.forget_device(&phone).is_empty());
        let stored = mailbox.piece("2BB", "both", "BB", true).unwrap();
        assert_eq!(stored.recipients, std::slice::from_ref(&laptop));
        assert_eq!(mailbox.piece("2BB", "one", "BB", true), None);
        assert!(mailbox.waiting(&phone, 100).0.is_empty());
        assert_eq!(&*mailbox.waiting(&laptop, 100).0[0].content, "AABB");
    }

    #[test]
    fn a_waiting_entry_is_known_however_many_came_after_it() {
        let mailbox = Mailbox::default();
        let phone = device("bob/phone");
        mailbox.store(mail("m", "a", 1, "AA"), vec![phone.clone()]);
        for i in 0..MAX_SEEN {
            mailbox.state.lock().note_seen(&format!("other{i}"));
        }
        assert!(!mailbox.state.lock().seen.contains("m"));
        assert!(!mailbox.begin("2BB", mail("m", "a", 1, ""), vec![phone], 0));
        assert_eq!(mailbox.state.lock().bytes, 2);
    }
}
