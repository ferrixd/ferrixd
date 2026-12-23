//! Metadata on the wire: what a client hears about other people's and
//! channels' keys, in the format it negotiated.
//!
//! `draft/metadata-3` uses the numerics 761 and 766 for replies,
//! notifications and synchronization alike; `draft/metadata-2` has a
//! `METADATA` message for the latter two. The commands themselves are in
//! [`crate::command`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;

use crate::cap::{Cap, CapSet};
use crate::command::channel_hides_members;
use crate::deliver::NetBatch;
use crate::numeric::{ERR_METADATASYNCLATER, RPL_KEYNOTSET, RPL_KEYVALUE};
use crate::session::prepend_tag;
use crate::state::{ChannelEntry, ClientEntry, Server};
use crate::wire::Line;

/// Room a synchronization leaves in the SendQ when it is queued at once
/// (batch markers, labels, and whatever else is on the way).
pub(crate) const SYNC_HEADROOM: usize = 64;

/// Seconds after which a postponed synchronization may be asked for.
const RETRY_AFTER: u32 = 2;

/// One key of a synchronization: target, key and value.
pub(crate) type Row = (String, String, String);

/// `key` of `target` is `value` (or not set), for a client that negotiated
/// `caps`.
pub(crate) fn line(
    server: &str,
    nick: &str,
    caps: CapSet,
    target: &str,
    key: &str,
    value: Option<&str>,
) -> Bytes {
    let line = Line::server(server);
    if caps.has(Cap::Metadata3) {
        let line = |code| line.code(code).param(nick).param(target).param(key);
        match value {
            Some(value) => line(RPL_KEYVALUE).param("*").trailing(value).build(),
            None => line(RPL_KEYNOTSET).trailing("Key not set").build(),
        }
    } else {
        let line = line.command("METADATA").param(target).param(key).param("*");
        match value {
            Some(value) => line.trailing(value).build(),
            None => line.build(),
        }
    }
}

/// Tell `entry` about a change, if it subscribed to `key`. The connection
/// `origin` made the change: its reply says the same as a `draft/metadata-3`
/// notification, so it gets no second copy.
fn notify(
    server: &Server,
    entry: &ClientEntry,
    target: &str,
    key: &str,
    value: Option<&str>,
    origin: Option<u64>,
) {
    notify_if(server, entry, target, key, value, |id, caps| {
        caps.has(Cap::Metadata2) || caps.has(Cap::Metadata3) && Some(id) != origin
    });
}

/// [`notify`] on the connections (ID and capabilities) that `wanted` accepts.
fn notify_if(
    server: &Server,
    entry: &ClientEntry,
    target: &str,
    key: &str,
    value: Option<&str>,
    wanted: impl Fn(u64, CapSet) -> bool,
) {
    let nick = {
        let data = entry.data.lock();
        // Before registration it has no nick to be addressed by; the
        // registration burst lists its metadata.
        if !data.registered || !data.metadata_subs.contains(key) {
            return;
        }
        data.nick.clone()
    };
    entry.for_each_connection(|conn| {
        let caps = conn.own_caps();
        if caps.metadata() && wanted(conn.id, caps) {
            conn.send_direct(line(&server.info.name, &nick, caps, target, key, value));
        }
    });
}

/// Tell the subscribed members of `channel` that its `key` changed.
pub(crate) fn announce_channel(
    server: &Server,
    channel: &ChannelEntry,
    key: &str,
    value: Option<&str>,
    origin: Option<u64>,
) {
    let name = channel.data.lock().name.clone();
    for (entry, _) in channel.member_snapshot() {
        notify(server, &entry, &name, key, value, origin);
    }
}

/// Tell the members of `channel` about `key` of `joiner`, who just came in.
pub(crate) fn announce_join(
    server: &Server,
    channel: &ChannelEntry,
    joiner: &ClientEntry,
    key: &str,
    value: &str,
) {
    let nick = joiner.nick();
    for (entry, _) in channel.member_snapshot() {
        if entry.id != joiner.id {
            notify(server, &entry, &nick, key, Some(value), None);
        }
    }
}

/// Tell the members of `channel` about the profile of `nick`, a user on a
/// linked server logged in to `account`, who just came in.
///
/// While that server's burst brings its users in, `batch` holds the JOINs.
/// Then a client that can synchronize is told to do so once, when the batch
/// ends: everybody's keys at once could overflow its queue.
pub(crate) fn announce_remote_join(
    server: &Server,
    channel: &ChannelEntry,
    nick: &str,
    account: &str,
    batch: Option<&NetBatch>,
) {
    let profile = server.accounts.profile(account);
    if profile.is_empty() || channel_hides_members(channel) {
        return;
    }
    for (entry, _) in channel.member_snapshot() {
        let subscribed = {
            let data = entry.data.lock();
            profile.keys().any(|key| data.metadata_subs.contains(key))
        };
        if !subscribed {
            continue;
        }
        let later = batch.is_some_and(|batch| batch.sync_at_end(&entry));
        for (key, value) in &profile {
            notify_if(server, &entry, nick, key, Some(value), |_, caps| {
                !(later && caps.metadata_sync())
            });
        }
    }
}

/// Tell everyone who can see `owner` that their `key` changed, and `owner`.
/// Before registration nobody can: a nick alone, without password and K-Line
/// check, does not speak to others. They learn the keys when `owner` comes
/// online or joins.
pub(crate) fn announce_user(
    server: &Server,
    owner: &Arc<ClientEntry>,
    key: &str,
    value: Option<&str>,
    origin: Option<u64>,
) {
    let (nick, channels) = {
        let data = owner.data.lock();
        if !data.registered {
            return;
        }
        (data.nick.clone(), data.channels.clone())
    };
    let channels = channels.iter().filter_map(|c| server.find_channel(c));
    let mut audience = audience(server, channels, &nick);
    if !audience.iter().any(|entry| entry.id == owner.id) {
        audience.push(owner.clone());
    }
    for entry in audience {
        notify(server, &entry, &nick, key, value, origin);
    }
}

/// [`announce_user`] for a user on a linked server.
pub(crate) fn announce_remote_user(
    server: &Server,
    channels: Vec<Arc<ChannelEntry>>,
    nick: &str,
    key: &str,
    value: Option<&str>,
) {
    for entry in audience(server, channels.into_iter(), nick) {
        notify(server, &entry, nick, key, value, None);
    }
}

/// The local users who share one of `channels` with `nick` or monitor them.
fn audience(
    server: &Server,
    channels: impl Iterator<Item = Arc<ChannelEntry>>,
    nick: &str,
) -> Vec<Arc<ClientEntry>> {
    let mut seen: HashSet<u64> = HashSet::new();
    let mut found = Vec::new();
    for channel in channels.filter(|c| !channel_hides_members(c)) {
        for (entry, _) in channel.member_snapshot() {
            if seen.insert(entry.id) {
                found.push(entry);
            }
        }
    }
    for entry in server.monitor_watchers(&server.fold(nick)) {
        if seen.insert(entry.id) {
            found.push(entry);
        }
    }
    found
}

/// The keys of `target` among `subs`, sorted.
fn add(
    rows: &mut Vec<Row>,
    target: &str,
    metadata: &HashMap<String, String>,
    subs: &HashSet<String>,
) {
    let mut keys: Vec<(&String, &String)> = metadata
        .iter()
        .filter(|(key, _)| subs.contains(*key))
        .collect();
    keys.sort();
    rows.extend(
        keys.into_iter()
            .map(|(key, value)| (target.to_owned(), key.clone(), value.clone())),
    );
}

/// The subscribed keys of `entry` itself, registered or not.
pub(crate) fn own_rows(entry: &ClientEntry, subs: &HashSet<String>) -> Vec<Row> {
    let mut rows = Vec::new();
    let data = entry.data.lock();
    add(&mut rows, &data.nick, &data.metadata, subs);
    rows
}

/// The subscribed keys of the user `folded`, here or on a linked server. A
/// connection that has not registered is nobody yet.
pub(crate) fn user_rows(server: &Server, folded: &str, subs: &HashSet<String>) -> Vec<Row> {
    let mut rows = Vec::new();
    if subs.is_empty() {
        return rows;
    }
    if let Some(client) = server.find_client(folded) {
        let data = client.data.lock();
        if data.registered {
            add(&mut rows, &data.nick, &data.metadata, subs);
        }
    } else if let Some(user) = server.find_remote_user(folded)
        && let Some(account) = &user.account
    {
        // The account's profile, as a direct `GET` on the nick answers.
        let profile = server.accounts.profile(account).into_iter().collect();
        add(&mut rows, &user.nick, &profile, subs);
    }
    rows
}

/// The subscribed keys of `channel` and, for a member, of the people in it.
/// Those in `seen` (folded nicks) are left out, and the others added to it.
fn channel_rows_once(
    server: &Server,
    viewer: u64,
    channel: &ChannelEntry,
    subs: &HashSet<String>,
    seen: &mut HashSet<String>,
) -> Vec<Row> {
    let mut rows = Vec::new();
    if subs.is_empty() {
        return rows;
    }
    let member = {
        let data = channel.data.lock();
        add(&mut rows, &data.name, &data.metadata, subs);
        data.member(viewer).is_some()
    };
    if member && !channel_hides_members(channel) {
        let local = channel.member_snapshot();
        let nicks = local.iter().map(|(entry, _)| entry.nick());
        let remote = channel.remote_member_snapshot();
        for nick in nicks.chain(remote.into_iter().map(|m| m.nick)) {
            let folded = server.fold(&nick);
            if !seen.contains(&folded) {
                rows.extend(user_rows(server, &folded, subs));
                seen.insert(folded);
            }
        }
    }
    rows
}

/// What synchronizing `channel` shows `viewer`.
pub(crate) fn channel_rows(
    server: &Server,
    viewer: u64,
    channel: &ChannelEntry,
    subs: &HashSet<String>,
) -> Vec<Row> {
    channel_rows_once(server, viewer, channel, subs, &mut HashSet::new())
}

/// What synchronizing `*ALL` shows `viewer`: themselves, the channels they
/// are in, the people there, and those they monitor.
pub(crate) fn all_rows(server: &Server, viewer: &ClientEntry, subs: &HashSet<String>) -> Vec<Row> {
    let (nick, channels, monitored) = {
        let data = viewer.data.lock();
        (
            data.nick.clone(),
            data.channels.clone(),
            data.monitor.clone(),
        )
    };
    let me = server.fold(&nick);
    let mut rows = user_rows(server, &me, subs);
    let mut seen = HashSet::from([me]);
    for channel in channels.iter().filter_map(|c| server.find_channel(c)) {
        rows.extend(channel_rows_once(
            server, viewer.id, &channel, subs, &mut seen,
        ));
    }
    for folded in monitored {
        if !seen.contains(&folded) {
            rows.extend(user_rows(server, &folded, subs));
            seen.insert(folded);
        }
    }
    rows
}

/// `ERR_METADATASYNCLATER`: the client may ask for `target` after `retry`
/// seconds.
pub(crate) fn sync_later(server: &str, nick: &str, target: &str, retry: u32) -> Bytes {
    Line::server(server)
        .code(ERR_METADATASYNCLATER)
        .param(nick)
        .param(target)
        .param(&retry.to_string())
        .trailing("Synchronize later with METADATA SYNC")
        .build()
}

/// Send `target`'s metadata to one connection without being asked, after a
/// JOIN or when a monitored user is online. A client of `draft/metadata-3`
/// gets the `metadata` batch `SYNC` would return, or is told to ask later if
/// that does not fit its queue. `outer` is the batch around it, if any.
///
/// `read` is called again once the batch is open: a change that is queued
/// after that read arrives behind the opener, so the client can tell that it
/// is the newer value.
pub(crate) fn push_sync(
    server: &Server,
    conn: &ClientEntry,
    nick: &str,
    target: &str,
    outer: Option<&str>,
    read: impl Fn() -> Vec<Row>,
) {
    let caps = conn.own_caps();
    let name = &server.info.name;
    if !caps.metadata() {
        return;
    }
    if !caps.metadata_sync() {
        for (who, key, value) in read() {
            conn.send_direct(line(name, nick, caps, &who, &key, Some(&value)));
        }
        return;
    }
    let nested = |bytes: Bytes| match outer {
        Some(outer) => prepend_tag(&bytes, &format!("batch={outer}")),
        None => bytes,
    };
    if read().len() + SYNC_HEADROOM > conn.send_room() {
        conn.send_direct(nested(sync_later(name, nick, target, RETRY_AFTER)));
        return;
    }
    let reference = server.history.next_msgid();
    conn.send_direct(nested(
        Line::server(name)
            .command("BATCH")
            .param(&format!("+{reference}"))
            .param("metadata")
            .param(target)
            .build(),
    ));
    let tag = format!("batch={reference}");
    for (who, key, value) in read() {
        let row = line(name, nick, caps, &who, &key, Some(&value));
        conn.send_direct(prepend_tag(&row, &tag));
    }
    conn.send_direct(nested(
        Line::server(name)
            .command("BATCH")
            .param(&format!("-{reference}"))
            .build(),
    ));
}
