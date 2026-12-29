//! End-to-end encryption: the key directory and the message carrier
//! (`ferrix.chat/e2ee`, `[e2ee]`). The mailbox for handshake messages is in
//! [`crate::mailbox`]; the protocol is described in ADR 0010 and
//! `docs/internals/message-encryption.md`.
//!
//! The server is a *blind* broker. Each logged-in account publishes, per
//! device, its account key, a last-resort key package with the device's
//! certificate, and a batch of one-time key packages. Anyone may list an
//! account's devices and fetch a device's bundle; each fetch hands out (and
//! removes) one one-time key, so it is used once.
//!
//! The server only ever stores **public** material, opaque to it (bounded
//! base64-ish strings); it cannot decrypt anything. Records are persisted and
//! synced over S2S (`SKEY`, last writer wins), so every server answers for
//! every account.
//!
//! An encrypted message is a `PRIVMSG`, `NOTICE` or `TAGMSG` with the
//! ciphertext in the client tag [`MESSAGE_TAG`]. The text of such a message
//! is always [`FALLBACK_TEXT`], set by the server: a client that cannot read
//! it, a plugin, a push service or a TS6 server sees that line and nothing
//! else. The history keeps the ciphertext as [`CIPHERTEXT_PREFIX`] followed
//! by the tag value; the search index never sees it.

use std::collections::{HashSet, VecDeque};

use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::config::E2eeConfig;

/// Marks the text of an end-to-end encrypted message in the history. No
/// message can have such a text: a line never holds a carriage return.
pub const CIPHERTEXT_PREFIX: &str = "\rferrix-e2ee:";

/// The client tag that carries the ciphertext of an encrypted message:
/// `1:<base64url of an MLS PrivateMessage>`.
pub const MESSAGE_TAG: &str = "+ferrix.chat/e2ee";

/// The text of every encrypted message, for whoever cannot read it.
pub const FALLBACK_TEXT: &str = "[Encrypted message: this client cannot show it]";

/// The client tag that carries one piece of an upload to `KEYS DATA`.
pub const UPLOAD_TAG: &str = "+ferrix.chat/data";

/// The tag that carries one piece of a long `KEYS` reply.
pub const DATA_TAG: &str = "ferrix.chat/data";

/// The longest piece in an [`UPLOAD_TAG`] or [`DATA_TAG`], and the longest
/// value of a [`MESSAGE_TAG`]: with the tag's name it stays below the 4094
/// bytes IRCv3 gives a client's tags.
pub const MAX_PIECE: usize = 4000;

/// The longest upload one connection may collect (base64url).
pub const MAX_UPLOAD: usize = 384 * 1024;

/// Longest single key string accepted: a key package with post-quantum keys
/// and a device certificate takes about 4 KB as base64.
const MAX_KEY_LEN: usize = 8192;

/// All keys of one device together, so that an account cannot use the
/// directory as storage.
const MAX_RECORD_LEN: usize = 256 * 1024;

/// One-time keys longer than this stay on the server they were published on:
/// a batch of them does not fit a link line. Fetched on another server, the
/// device's bundle comes with its last-resort key alone.
const MAX_SYNCED_PREKEY: usize = 512;

/// The longest record sent over a link in one `SKEY` line.
const MAX_SYNCED_RECORD: usize = 14 * 1024;

/// Accounts whose device changes one user may be told about.
const MAX_WATCHED: usize = 2000;

/// Whether `text` is only base64url, without padding.
#[must_use]
pub fn is_base64url(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Whether `value` is a [`MESSAGE_TAG`] value: version 1 and the base64url of
/// something that starts like an MLS 1.0 `PrivateMessage`. A server cannot
/// tell ciphertext from anything else, but a client that puts readable text
/// there by mistake is stopped.
#[must_use]
pub fn valid_message(value: &str) -> bool {
    // The bytes 00 01 (mls10) 00 02 (mls_private_message).
    value.len() <= MAX_PIECE
        && value.strip_prefix("1:").is_some_and(|body| {
            is_base64url(body)
                && body.strip_prefix("AAEAA").is_some_and(|rest| {
                    rest.len() > 32 && rest.starts_with(|c| ('g'..='v').contains(&c))
                })
        })
}

/// The ciphertext in a message's client tags (`key=value;…`): the value of
/// [`MESSAGE_TAG`], if there is a valid one.
#[must_use]
pub fn sealed_value(tags: &str) -> Option<&str> {
    tags.split(';')
        .find_map(|tag| tag.strip_prefix(MESSAGE_TAG)?.strip_prefix('='))
        .filter(|value| valid_message(value))
}

/// The text the history keeps for a message: its ciphertext if it is
/// encrypted, `text` otherwise.
#[must_use]
pub fn stored_text(text: &str, sealed: Option<&str>) -> String {
    match sealed {
        Some(value) => format!("{CIPHERTEXT_PREFIX}{value}"),
        None => text.to_owned(),
    }
}

/// The client tags of a stored encrypted message, or `None` if `text` is not
/// one.
#[must_use]
pub fn stored_tag(text: &str) -> Option<String> {
    let value = text.strip_prefix(CIPHERTEXT_PREFIX)?;
    valid_message(value).then(|| format!("{MESSAGE_TAG}={value}"))
}

/// Whether a message of the history is an encrypted one: a text with its
/// ciphertext in place of the text, or a `TAGMSG` with its tags.
#[must_use]
pub fn is_sealed(message: &crate::history::StoredMessage) -> bool {
    match message.kind {
        crate::history::MessageKind::Tagmsg => sealed_value(&message.text).is_some(),
        _ => stored_tag(&message.text).is_some(),
    }
}

/// Whether a client tag (`key=value`) says something about the content of a
/// conversation: more than that somebody is typing, and not encrypted.
fn is_plaintext_tag(tag: &str) -> bool {
    let (key, value) = tag.split_once('=').unwrap_or((tag, ""));
    match key {
        MESSAGE_TAG => !valid_message(value),
        "+typing"
        | "+draft/typing"
        | "+draft/persist"
        | crate::calls::CALL_TAG
        | crate::calls::CALL_ID_TAG
        | crate::calls::REASON_TAG => false,
        _ => true,
    }
}

/// Whether the tags of a `TAGMSG` say anything about the content of a
/// conversation.
#[must_use]
pub fn tags_are_plaintext(tags: &str) -> bool {
    tags.split(';').any(is_plaintext_tag)
}

/// The tags of an encrypted `TAGMSG` without those that would tell the server
/// more than it must know, such as the message a reaction belongs to. Other
/// tags stay as they are.
#[must_use]
pub fn without_plaintext(tags: String) -> String {
    if sealed_value(&tags).is_none() || !tags_are_plaintext(&tags) {
        return tags;
    }
    let kept: Vec<&str> = tags.split(';').filter(|t| !is_plaintext_tag(t)).collect();
    kept.join(";")
}

/// One device's published public material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    /// Long-term public identity key.
    pub identity_key: String,
    /// Medium-term signed prekey.
    pub signed_prekey: String,
    /// Signature over `signed_prekey` by the identity key.
    pub signature: String,
    /// Remaining one-time prekeys.
    #[serde(default)]
    pub prekeys: Vec<String>,
    /// Last change (epoch ms) — the S2S sync clock.
    #[serde(default)]
    pub updated_ms: u64,
}

impl DeviceRecord {
    /// What a linked server gets: the record without one-time keys that are
    /// too long for a link (see [`MAX_SYNCED_PREKEY`]).
    #[must_use]
    pub fn synced_json(&self) -> Option<String> {
        if !self.has_local_keys() {
            let json = serde_json::to_string(self).ok()?;
            if json.len() <= MAX_SYNCED_RECORD {
                return Some(json);
            }
        }
        self.bare_json()
    }

    /// The record without one-time keys.
    fn bare_json(&self) -> Option<String> {
        let bare = Self {
            identity_key: self.identity_key.clone(),
            signed_prekey: self.signed_prekey.clone(),
            signature: self.signature.clone(),
            prekeys: Vec::new(),
            updated_ms: self.updated_ms,
        };
        serde_json::to_string(&bare).ok()
    }

    /// Whether one-time keys here are too long to be sent to other servers.
    #[must_use]
    pub fn has_local_keys(&self) -> bool {
        self.prekeys.iter().any(|k| k.len() > MAX_SYNCED_PREKEY)
    }

    /// Note a change that other servers are told about. One they are not told
    /// about must leave the clock alone: a removal on another server, which
    /// does not know the new clock, would be refused here as too old.
    fn touch(&mut self) {
        self.updated_ms = crate::state::now_millis().max(self.updated_ms + 1);
    }

    fn len(&self) -> usize {
        self.identity_key.len()
            + self.signed_prekey.len()
            + self.signature.len()
            + self.prekeys.iter().map(String::len).sum::<usize>()
    }

    /// Whether other devices must take this for another device than `other`:
    /// not for a new last-resort key alone.
    fn same_device(&self, other: &Self) -> bool {
        self.identity_key == other.identity_key && self.signature == other.signature
    }
}

/// Why a publish was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishError {
    /// Malformed bundle or key.
    Invalid,
    /// The account already has `max_devices` other devices.
    TooManyDevices,
    /// More one-time prekeys than allowed.
    TooManyPrekeys,
}

/// Whether `key` is an acceptable opaque key string.
#[must_use]
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY_LEN
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
}

/// Whether `id` is an acceptable device id.
#[must_use]
pub fn valid_device(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The key directory.
#[derive(Debug, Default)]
pub struct KeyDirectory {
    config: RwLock<E2eeConfig>,
    /// (folded account, device id) → record.
    devices: DashMap<(String, String), DeviceRecord>,
    /// Per-client bundle-fetch windows (epoch ms).
    fetches: DashMap<u64, VecDeque<u64>>,
    /// Removal clocks of withdrawn devices, so a stale copy from a peer
    /// (netsplit burst, forwarded sync) cannot bring one back.
    removed: DashMap<(String, String), u64>,
    /// Removal records dropped since the last [`KeyDirectory::take_evicted`],
    /// for the caller to delete from the database.
    evicted: Mutex<Vec<(String, String)>>,
    /// Folded account → the users told when its devices change: those that
    /// asked for its devices.
    watchers: DashMap<String, HashSet<u64>>,
    /// The accounts each of those users watches.
    watched: DashMap<u64, HashSet<String>>,
    /// Accounts whose devices changed since the last
    /// [`KeyDirectory::take_changed`].
    changed: Mutex<Vec<String>>,
}

/// How long a removal is remembered. A server that was split off for longer
/// can bring a removed device back.
pub const TOMBSTONE_TTL_MS: u64 = 90 * 24 * 3600 * 1000;

/// Removals remembered per account. Without a limit, publishing and removing
/// devices in a loop would grow the directory and the database for ever.
const MAX_TOMBSTONES: usize = 100;

impl KeyDirectory {
    /// Replace the policy (config apply / REHASH).
    pub fn set_config(&self, config: E2eeConfig) {
        *self.config.write() = config;
    }

    /// The current policy.
    #[must_use]
    pub fn config(&self) -> E2eeConfig {
        self.config.read().clone()
    }

    /// Publish (replace) a device's bundle for `account` (folded).
    ///
    /// # Errors
    ///
    /// Returns why the bundle was refused.
    pub fn publish(
        &self,
        account: &str,
        device: &str,
        mut record: DeviceRecord,
    ) -> Result<DeviceRecord, PublishError> {
        let config = self.config.read().clone();
        if !valid_device(device)
            || ![
                &record.identity_key,
                &record.signed_prekey,
                &record.signature,
            ]
            .iter()
            .all(|k| valid_key(k))
            || !record.prekeys.iter().all(|k| valid_key(k))
        {
            return Err(PublishError::Invalid);
        }
        if record.prekeys.len() > config.max_prekeys {
            return Err(PublishError::TooManyPrekeys);
        }
        if record.len() > MAX_RECORD_LEN {
            return Err(PublishError::TooManyPrekeys);
        }
        // What other servers get at least must fit a link line.
        if record
            .bare_json()
            .is_none_or(|j| j.len() > MAX_SYNCED_RECORD)
        {
            return Err(PublishError::Invalid);
        }
        let key = (account.to_owned(), device.to_owned());
        let others = self
            .devices
            .iter()
            .filter(|r| r.key().0 == account && r.key().1 != device)
            .count();
        if !self.devices.contains_key(&key) && others >= config.max_devices {
            return Err(PublishError::TooManyDevices);
        }
        let previous = self
            .devices
            .get(&key)
            .map_or(0, |r| r.updated_ms)
            .max(self.removed.get(&key).map_or(0, |t| *t));
        record.updated_ms = crate::state::now_millis().max(previous + 1);
        self.removed.remove(&key);
        let replaced = self.devices.insert(key, record.clone());
        if !replaced.is_some_and(|old| old.same_device(&record)) {
            self.note_changed(account);
        }
        Ok(record)
    }

    /// Append one-time prekeys to an existing device (bounded by
    /// `max_prekeys`). Returns the updated record to sync.
    ///
    /// # Errors
    ///
    /// Returns why the keys were refused (`Invalid` also for an unknown
    /// device).
    pub fn add_prekeys(
        &self,
        account: &str,
        device: &str,
        keys: &[&str],
    ) -> Result<DeviceRecord, PublishError> {
        if keys.is_empty() || !keys.iter().all(|k| valid_key(k)) {
            return Err(PublishError::Invalid);
        }
        let max = self.config.read().max_prekeys;
        let mut entry = self
            .devices
            .get_mut(&(account.to_owned(), device.to_owned()))
            .ok_or(PublishError::Invalid)?;
        if entry.prekeys.len() + keys.len() > max
            || entry.len() + keys.iter().map(|k| k.len()).sum::<usize>() > MAX_RECORD_LEN
        {
            return Err(PublishError::TooManyPrekeys);
        }
        entry.prekeys.extend(keys.iter().map(|k| (*k).to_owned()));
        if !entry.has_local_keys() {
            entry.touch();
        }
        Ok(entry.clone())
    }

    /// Count a bundle fetch by client `id`; `false` past `fetches_per_minute`.
    pub fn allow_fetch(&self, id: u64) -> bool {
        let limit = self.config.read().fetches_per_minute as usize;
        let now = crate::state::now_millis();
        let mut window = self.fetches.entry(id).or_default();
        while window
            .front()
            .is_some_and(|&t| now.saturating_sub(t) >= 60_000)
        {
            window.pop_front();
        }
        if window.len() >= limit {
            return false;
        }
        window.push_back(now);
        true
    }

    /// Drop a disconnected client's rate window and watches.
    pub fn forget_client(&self, id: u64) {
        self.fetches.remove(&id);
        let watched = self.watched.remove(&id).map(|(_, accounts)| accounts);
        for account in watched.into_iter().flatten() {
            if let Some(mut watchers) = self.watchers.get_mut(&account) {
                watchers.remove(&id);
            }
            self.watchers.remove_if(&account, |_, w| w.is_empty());
        }
    }

    /// Tell user `id` from now on when `account`'s devices change. Past
    /// [`MAX_WATCHED`] accounts it is not told about further ones.
    pub fn watch(&self, id: u64, account: &str) {
        {
            let mut watched = self.watched.entry(id).or_default();
            if watched.len() >= MAX_WATCHED || !watched.insert(account.to_owned()) {
                return;
            }
        }
        self.watchers
            .entry(account.to_owned())
            .or_default()
            .insert(id);
    }

    /// The users to tell when `account`'s devices change.
    #[must_use]
    pub fn watchers(&self, account: &str) -> Vec<u64> {
        self.watchers
            .get(account)
            .map(|w| w.iter().copied().collect())
            .unwrap_or_default()
    }

    fn note_changed(&self, account: &str) {
        self.changed.lock().push(account.to_owned());
    }

    /// The accounts whose devices changed since the last call.
    #[must_use]
    pub fn take_changed(&self) -> Vec<String> {
        std::mem::take(&mut *self.changed.lock())
    }

    /// The record of a device, with its one-time keys.
    #[must_use]
    pub fn record(&self, account: &str, device: &str) -> Option<DeviceRecord> {
        self.devices
            .get(&(account.to_owned(), device.to_owned()))
            .map(|r| r.value().clone())
    }

    /// Whether `account` has published `device`.
    #[must_use]
    pub fn has_device(&self, account: &str, device: &str) -> bool {
        self.devices
            .contains_key(&(account.to_owned(), device.to_owned()))
    }

    /// The one-time keys `device` has left here.
    #[must_use]
    pub fn prekeys_left(&self, account: &str, device: &str) -> usize {
        self.devices
            .get(&(account.to_owned(), device.to_owned()))
            .map_or(0, |r| r.prekeys.len())
    }

    /// Remove a device. Returns its tombstone clock when it existed.
    pub fn remove(&self, account: &str, device: &str) -> Option<u64> {
        let key = (account.to_owned(), device.to_owned());
        let (_, record) = self.devices.remove(&key)?;
        let clock = crate::state::now_millis().max(record.updated_ms + 1);
        self.removed.insert(key, clock);
        self.note_changed(account);
        self.bound_tombstones(account);
        Some(clock)
    }

    /// Keep the newest [`MAX_TOMBSTONES`] removals of `account`.
    fn bound_tombstones(&self, account: &str) {
        let mut held: Vec<(u64, String)> = self
            .removed
            .iter()
            .filter(|r| r.key().0 == account)
            .map(|r| (*r.value(), r.key().1.clone()))
            .collect();
        if held.len() <= MAX_TOMBSTONES {
            return;
        }
        held.sort_unstable();
        let excess = held.len() - MAX_TOMBSTONES;
        for (_, device) in held.into_iter().take(excess) {
            self.evict((account.to_owned(), device));
        }
    }

    /// Forget removals older than [`TOMBSTONE_TTL_MS`].
    pub fn expire_tombstones(&self, now_ms: u64) {
        let expired: Vec<(String, String)> = self
            .removed
            .iter()
            .filter(|r| now_ms.saturating_sub(*r.value()) > TOMBSTONE_TTL_MS)
            .map(|r| r.key().clone())
            .collect();
        for key in expired {
            self.evict(key);
        }
    }

    fn evict(&self, key: (String, String)) {
        if self.removed.remove(&key).is_some() {
            self.evicted.lock().push(key);
        }
    }

    /// The removal records dropped since the last call.
    #[must_use]
    pub fn take_evicted(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.evicted.lock())
    }

    /// An account's devices: (device id, identity key, one-time prekeys left).
    #[must_use]
    pub fn devices(&self, account: &str) -> Vec<(String, String, usize)> {
        let mut out: Vec<(String, String, usize)> = self
            .devices
            .iter()
            .filter(|r| r.key().0 == account)
            .map(|r| (r.key().1.clone(), r.identity_key.clone(), r.prekeys.len()))
            .collect();
        out.sort();
        out
    }

    /// Fetch a device's bundle, consuming one one-time prekey (if any is
    /// left). Returns the bundle to hand out and the updated record to store
    /// and sync, `None` if the fetch changed nothing.
    pub fn fetch(
        &self,
        account: &str,
        device: &str,
    ) -> Option<(DeviceRecord, Option<DeviceRecord>)> {
        let mut entry = self
            .devices
            .get_mut(&(account.to_owned(), device.to_owned()))?;
        if entry.prekeys.is_empty() {
            return Some((entry.clone(), None));
        }
        let one_time = entry.prekeys.remove(0);
        if one_time.len() <= MAX_SYNCED_PREKEY {
            entry.touch();
        }
        let updated = entry.clone();
        let handed = DeviceRecord {
            prekeys: vec![one_time],
            ..updated.clone()
        };
        Some((handed, Some(updated)))
    }

    /// Apply a record (or a removal, `None`) from a peer or persistence;
    /// last writer wins. Returns whether it changed anything.
    pub fn apply(
        &self,
        account: &str,
        device: &str,
        record: Option<DeviceRecord>,
        updated_ms: u64,
    ) -> bool {
        let key = (account.to_owned(), device.to_owned());
        let newest = self
            .devices
            .get(&key)
            .map(|r| r.updated_ms)
            .into_iter()
            .chain(self.removed.get(&key).map(|t| *t))
            .max();
        if newest.is_some_and(|t| t >= updated_ms) {
            return false;
        }
        match record {
            Some(mut record) => {
                record.updated_ms = updated_ms;
                self.removed.remove(&key);
                let old = self.devices.get(&key).map(|r| r.value().clone());
                let same = old.as_ref().is_some_and(|old| old.same_device(&record));
                // A peer does not send one-time keys that are too long for a
                // link: those published here are still good. Not after the
                // device published anew, with another last-resort key: it
                // forgets the older ones then.
                if let Some(old) = old.filter(|old| {
                    same && old.signed_prekey == record.signed_prekey && record.prekeys.is_empty()
                }) {
                    record.prekeys = old.prekeys;
                    record.prekeys.retain(|k| k.len() > MAX_SYNCED_PREKEY);
                }
                self.devices.insert(key, record);
                if !same {
                    self.note_changed(account);
                }
            }
            None => {
                if self.devices.remove(&key).is_some() {
                    self.note_changed(account);
                }
                self.removed.insert(key, updated_ms);
                self.bound_tombstones(account);
            }
        }
        true
    }

    /// Every removal tombstone: (account, device, clock) — S2S burst.
    #[must_use]
    pub fn tombstones(&self) -> Vec<(String, String, u64)> {
        self.removed
            .iter()
            .map(|r| (r.key().0.clone(), r.key().1.clone(), *r.value()))
            .collect()
    }

    /// Every record (S2S burst, persistence).
    #[must_use]
    pub fn snapshot(&self) -> Vec<(String, String, DeviceRecord)> {
        self.devices
            .iter()
            .map(|r| (r.key().0.clone(), r.key().1.clone(), r.value().clone()))
            .collect()
    }

    /// Forget every device of an account (account deletion), leaving
    /// tombstones. Returns the devices with their removal clocks.
    pub fn forget_account(&self, account: &str) -> Vec<(String, u64)> {
        let gone: Vec<String> = self
            .devices
            .iter()
            .filter(|r| r.key().0 == account)
            .map(|r| r.key().1.clone())
            .collect();
        gone.into_iter()
            .filter_map(|device| {
                let clock = self.remove(account, &device)?;
                Some((device, clock))
            })
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn removals_are_bounded_per_account_and_in_time() {
        let keys = KeyDirectory::default();
        for i in 0..MAX_TOMBSTONES + 5 {
            let device = format!("d{i}");
            keys.publish("alice", &device, bundle(&[])).unwrap();
            assert!(keys.remove("alice", &device).is_some());
        }
        keys.publish("bob", "b", bundle(&[])).unwrap();
        keys.remove("bob", "b").unwrap();
        assert_eq!(keys.tombstones().len(), MAX_TOMBSTONES + 1);
        assert_eq!(keys.take_evicted().len(), 5);
        assert!(keys.take_evicted().is_empty());
        keys.expire_tombstones(crate::state::now_millis());
        assert_eq!(keys.tombstones().len(), MAX_TOMBSTONES + 1);
        keys.expire_tombstones(crate::state::now_millis() + TOMBSTONE_TTL_MS + 60_000);
        assert!(keys.tombstones().is_empty());
        assert_eq!(keys.take_evicted().len(), MAX_TOMBSTONES + 1);
    }

    fn bundle(prekeys: &[&str]) -> DeviceRecord {
        DeviceRecord {
            identity_key: "SWRlbnRpdHk=".into(),
            signed_prekey: "c3Br".into(),
            signature: "c2ln".into(),
            prekeys: prekeys.iter().map(|s| (*s).to_owned()).collect(),
            updated_ms: 0,
        }
    }

    #[test]
    fn one_time_prekeys_are_handed_out_once() {
        let dir = KeyDirectory::default();
        dir.set_config(E2eeConfig {
            enabled: true,
            policy: crate::config::MessageE2ee::Optional,
            max_devices: 2,
            max_prekeys: 3,
            fetches_per_minute: 30,
        });
        dir.publish("alice", "phone", bundle(&["pk1", "pk2"]))
            .unwrap();
        let (first, _) = dir.fetch("alice", "phone").unwrap();
        assert_eq!(first.prekeys, ["pk1"]);
        let (second, _) = dir.fetch("alice", "phone").unwrap();
        assert_eq!(second.prekeys, ["pk2"]);
        let (third, _) = dir.fetch("alice", "phone").unwrap();
        assert!(third.prekeys.is_empty(), "fallback: signed prekey only");
        dir.add_prekeys("alice", "phone", &["pk3"]).unwrap();
        assert_eq!(
            dir.add_prekeys("alice", "phone", &["a", "b", "c"]),
            Err(PublishError::TooManyPrekeys)
        );
        assert_eq!(
            dir.add_prekeys("alice", "laptop", &["a"]),
            Err(PublishError::Invalid)
        );
        assert_eq!(dir.fetch("alice", "phone").unwrap().0.prekeys, ["pk3"]);
        assert_eq!(
            dir.devices("alice"),
            [("phone".into(), "SWRlbnRpdHk=".into(), 0)]
        );
    }

    #[test]
    fn long_one_time_keys_stay_on_their_server() {
        let long = "k".repeat(4000);
        let record = bundle(&[&long, "short"]);
        let sent: DeviceRecord = serde_json::from_str(&record.synced_json().unwrap()).unwrap();
        assert!(sent.prekeys.is_empty());
        assert!(record.synced_json().unwrap().len() < MAX_SYNCED_RECORD);
        let short = bundle(&["short"]);
        assert!(short.synced_json().unwrap().contains("short"));

        // A record from a peer, which never has them, does not lose them,
        // unless it is another device by then.
        let dir = KeyDirectory::default();
        dir.publish("a", "d", bundle(&[&long])).unwrap();
        let later = crate::state::now_millis() + 1000;
        assert!(dir.apply("a", "d", Some(bundle(&[])), later));
        assert_eq!(dir.prekeys_left("a", "d"), 1);
        let mut anew = bundle(&[]);
        anew.signed_prekey = "bmV3".into();
        assert!(dir.apply("a", "d", Some(anew), later + 1));
        assert_eq!(dir.prekeys_left("a", "d"), 0);
        let mut other = bundle(&[]);
        other.signature = "b3RoZXI".into();
        let _ = dir.take_changed();
        assert!(dir.apply("a", "d", Some(other), later + 2));
        assert_eq!(dir.prekeys_left("a", "d"), 0);
        assert_eq!(dir.take_changed(), ["a"]);
    }

    #[test]
    fn what_no_peer_is_told_does_not_hold_up_a_removal() {
        let long = "k".repeat(4000);
        let dir = KeyDirectory::default();
        // Published on a server whose clock is a little behind.
        let mut record = bundle(&[&long, &long]);
        record.updated_ms = 5;
        dir.devices.insert(("a".into(), "d".into()), record);
        assert!(dir.fetch("a", "d").unwrap().1.is_some());
        dir.add_prekeys("a", "d", &[&long]).unwrap();
        assert_eq!(dir.record("a", "d").unwrap().updated_ms, 5);
        assert!(dir.apply("a", "d", None, 6));
        assert!(dir.devices("a").is_empty());
    }

    #[test]
    fn a_ciphertext_is_told_from_text() {
        let body = format!("1:AAEAAh{}", "A".repeat(40));
        assert!(valid_message(&body));
        for bad in [
            "1:aGVsbG8gd29ybGQgdGhpcyBpcyBwbGFpbiB0ZXh0IG9mIGEgdXNlcg".to_owned(),
            body.replacen('1', "2", 1),
            format!("{body} text"),
            format!("1:AAEAAh{}", "A".repeat(MAX_PIECE)),
            "1:AAEAAh".to_owned(),
        ] {
            assert!(!valid_message(&bad), "{bad}");
        }
        let tags = format!("+draft/persist;{MESSAGE_TAG}={body}");
        assert_eq!(sealed_value(&tags), Some(body.as_str()));
        assert_eq!(sealed_value("+ferrix.chat/e2eex=1:AAEAAh"), None);
        let stored = stored_text(FALLBACK_TEXT, Some(&body));
        assert_eq!(stored_tag(&stored), Some(format!("{MESSAGE_TAG}={body}")));
        assert_eq!(stored_tag("\rferrix-e2ee:Y2lwaGVy"), None);
        // The same as the text of somebody, which no line can start with.
        let text = stored.trim_start();
        assert_eq!(stored_text(text, None), text);
        assert_eq!(stored_tag(text), None);
        let line = format!("PRIVMSG bob :{stored}");
        assert!(
            ferrix_protocol::parse(line.as_bytes(), &ferrix_protocol::Limits::default()).is_err()
        );
        assert!(!tags_are_plaintext("+typing=active"));
        assert!(!tags_are_plaintext(&tags));
        assert!(tags_are_plaintext("+typing=active;+draft/react=x"));
        assert!(tags_are_plaintext("+draft/persist;+ferrix.chat/e2ee=hello"));
        let more = format!("+draft/reply=m1;{tags};{MESSAGE_TAG}=hello");
        assert_eq!(without_plaintext(more), tags);
        let open = "+draft/react=x;+draft/reply=m1".to_owned();
        assert_eq!(without_plaintext(open.clone()), open);
    }

    #[test]
    fn a_bundle_no_link_can_carry_is_refused() {
        let dir = KeyDirectory::default();
        let mut long = bundle(&[]);
        long.identity_key = "A".repeat(MAX_KEY_LEN);
        dir.publish("a", "d", long.clone()).unwrap();
        long.signed_prekey = "A".repeat(MAX_KEY_LEN);
        assert_eq!(dir.publish("a", "e", long), Err(PublishError::Invalid));
    }

    #[test]
    fn bounds_and_validation() {
        let dir = KeyDirectory::default();
        dir.set_config(E2eeConfig {
            enabled: true,
            policy: crate::config::MessageE2ee::Optional,
            max_devices: 1,
            max_prekeys: 1,
            fetches_per_minute: 30,
        });
        assert_eq!(
            dir.publish("a", "d1", bundle(&["x", "y"])),
            Err(PublishError::TooManyPrekeys)
        );
        dir.publish("a", "d1", bundle(&[])).unwrap();
        assert_eq!(
            dir.publish("a", "d2", bundle(&[])),
            Err(PublishError::TooManyDevices)
        );
        assert_eq!(
            dir.publish("a", "bad id", bundle(&[])),
            Err(PublishError::Invalid)
        );
        let mut evil = bundle(&[]);
        evil.identity_key = "has space".into();
        assert_eq!(dir.publish("a", "d1", evil), Err(PublishError::Invalid));
    }

    #[test]
    fn sync_is_last_writer_wins() {
        let dir = KeyDirectory::default();
        assert!(dir.apply("a", "d", Some(bundle(&[])), 10));
        assert!(!dir.apply("a", "d", Some(bundle(&["old"])), 5));
        assert!(dir.apply("a", "d", None, 11));
        assert!(dir.devices("a").is_empty());
        // A stale copy (e.g. a peer's burst after a netsplit) cannot bring a
        // removed device back; a newer publish can.
        assert!(!dir.apply("a", "d", Some(bundle(&[])), 10));
        assert!(dir.devices("a").is_empty());
        assert_eq!(dir.tombstones(), [("a".to_owned(), "d".to_owned(), 11)]);
        assert!(!dir.apply("a", "d", None, 11), "a repeated removal stops");
        assert!(dir.apply("a", "d", Some(bundle(&[])), 12));
        assert!(dir.tombstones().is_empty());
        // A local removal leaves a tombstone too.
        let clock = dir.remove("a", "d").unwrap();
        assert!(!dir.apply("a", "d", Some(bundle(&[])), clock - 1));
    }
}
