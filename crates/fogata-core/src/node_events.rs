//! What the network node tells the core: its events pumped into the core's state one at a
//! time (a panic in one loses that one only), the state read again when events were lost,
//! and the friends and profiles that changed saved a moment later.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak, atomic::Ordering},
    time::Instant,
};

use fogata_crypto::{DevicePublicKey, GroupId};
use fogata_friends::{Animation, FriendBook, Profile};
use fogata_net::{GroupSetup, NodeEvent, NodeEvents, Path, RoomChange};

use crate::{
    CoreEvent, Inner, calls, direct, now_ms, saves,
    store::{DeclineLeave, Offered, Store},
    writer,
};

/// Most animations of other devices kept: a few for each friend and member.
const MAX_ANIMATIONS: usize = 512;

/// How long [`Core::shutdown`](crate::Core::shutdown) waits for the node's last events to be handled.
pub(crate) const PUMP_DRAIN: std::time::Duration = std::time::Duration::from_secs(10);

/// Turns the node's events into saved files and screen events. The node's events end when it
/// stops: on purpose, or when an internal error stopped it, which the screens are told. A
/// panic while one event is handled is logged and loses that event only.
pub(crate) async fn pump<T: Pumped<E>, E>(target: Weak<T>, mut events: impl EventSource<E>) {
    use futures::FutureExt as _;
    while let Some(event) = events.next().await {
        let Some(target) = target.upgrade() else {
            return;
        };
        // A panic while one event is handled loses that event only: the pump going with it
        // would leave the app waiting for events that never come, and no `Stopped`.
        if std::panic::AssertUnwindSafe(target.handle(event))
            .catch_unwind()
            .await
            .is_err()
        {
            tracing::error!("an event of the network node could not be handled; it is skipped");
        }
    }
    if let Some(target) = target.upgrade() {
        target.ended();
    }
}

/// The node dropped events this core fell far behind on: the groups, the members connected,
/// the friends and the voice rooms are read anew from it, and the screens look again (they
/// read the rooms anew on `GroupsChanged`). Groups offered and friend requests are never
/// dropped (see fogata-net's events.rs).
pub(crate) async fn resync(inner: &Arc<Inner>) {
    tracing::warn!("the network node dropped events; reading the groups and friends anew");
    let Some(groups) = read_again(RESYNC_TRIES, || inner.node.groups()).await else {
        // A node that stopped ends the events, and the screens are told (`Pumped::ended`).
        tracing::error!("the network node did not say its groups; what is shown may be old");
        return;
    };
    let mut online: HashMap<GroupId, HashMap<DevicePublicKey, Path>> = HashMap::new();
    let mut connected = HashSet::new();
    let before = direct::take_connected(inner);
    for group in groups.iter().map(|g| g.group_id) {
        Box::pin(handle(inner, NodeEvent::GroupChanged(group))).await;
        for (device, path) in inner.node.members(group).await.unwrap_or_default() {
            connected.insert((group, device));
            if !direct::on_member_connected(inner, group, device).await {
                online.entry(group).or_default().insert(device, path);
            }
        }
    }
    direct::forget_gone(inner, &before, &connected);
    rooms_anew(inner, groups.iter().map(|g| g.group_id)).await;
    let friends = inner.node.friends_online().await.unwrap_or_default();
    {
        let mut state = inner.lock();
        state.online = online;
        state.friends_online = friends.into_iter().collect();
    }
    Box::pin(handle(inner, NodeEvent::FriendsChanged)).await;
    calls::resync(inner).await;
    inner.emit(CoreEvent::JoinAsksChanged);
    inner.emit(CoreEvent::GroupsChanged);
}

/// The voice rooms of `groups` as the node knows them now, for what this core keeps of the
/// room events it may have missed: when a room was last seen open (`last_room`, which an
/// opening dropped would have set). A call's rooms are read by `calls::resync`, and a
/// chat's group has none.
async fn rooms_anew(inner: &Arc<Inner>, groups: impl Iterator<Item = GroupId>) {
    let mut changed = false;
    for group in groups {
        if inner.is_call(group) || direct::friend_of(inner, &group).is_some() {
            continue;
        }
        let Ok(rooms) = inner.node.rooms(group).await else {
            continue;
        };
        let Some(started_ms) = rooms.iter().map(|(_, room)| room.started_ms).max() else {
            continue;
        };
        let mut state = inner.lock();
        let last = state
            .meta
            .last_room
            .entry(hex::encode(group.as_bytes()))
            .or_default();
        if *last < started_ms {
            *last = started_ms;
            changed = true;
        }
    }
    if changed {
        inner.save_meta();
    }
}

/// How long [`read_again`] waits after each failed try: an answer lost to a panic in the
/// node's turn comes at the next.
const RESYNC_TRIES: [std::time::Duration; 3] = [
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(5),
];

/// What `read` gives, tried again after each wait of `tries` while it fails.
async fn read_again<T, E, F: std::future::Future<Output = std::result::Result<T, E>>>(
    tries: [std::time::Duration; 3],
    mut read: impl FnMut() -> F,
) -> Option<T> {
    for wait in tries {
        if let Ok(read) = read().await {
            return Some(read);
        }
        tokio::time::sleep(wait).await;
    }
    read().await.ok()
}

/// What [`pump`] hands the node's events to: the core, or a test's.
pub(crate) trait Pumped<E>: Send + Sync + 'static {
    fn handle(self: Arc<Self>, event: E) -> impl std::future::Future<Output = ()> + Send;

    /// The events ended while this still runs.
    fn ended(&self);
}

impl Pumped<NodeEvent> for Inner {
    async fn handle(self: Arc<Self>, event: NodeEvent) {
        handle(&self, event).await
    }

    fn ended(&self) {
        if !self.stopping.load(Ordering::Relaxed) {
            tracing::error!("the network node stopped by itself; Fogata must be restarted");
            self.emit(CoreEvent::Stopped);
        }
    }
}

/// Where [`pump`] takes events from, in order: the node's, or a test's.
pub(crate) trait EventSource<E> {
    fn next(&mut self) -> impl std::future::Future<Output = Option<E>> + Send;
}

impl EventSource<NodeEvent> for NodeEvents {
    fn next(&mut self) -> impl std::future::Future<Output = Option<NodeEvent>> + Send {
        self.recv()
    }
}

/// Writes the friend book now, or with the rest of the burst of changes it belongs to (see
/// saves.rs).
fn save_friends_soon(inner: &Arc<Inner>, book: FriendBook) {
    let (when, book) = {
        let mut state = inner.lock();
        let when = state.friends_saves.changed(Instant::now());
        if when == saves::When::Now {
            (when, Some(book))
        } else {
            state.unsaved_book = Some(book);
            (when, None)
        }
    };
    match when {
        saves::When::Now => {
            if let Some(book) = book {
                save_friends(inner, book);
            }
        }
        saves::When::In(wait) => {
            let inner = Arc::downgrade(inner);
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                if let Some(inner) = inner.upgrade() {
                    save_waiting_friends(&inner);
                }
            });
        }
        saves::When::Waiting => {}
    }
}

/// Writes the friend book if a write waits, or again the last one if its write failed.
pub(crate) fn save_waiting_friends(inner: &Inner) {
    let book = {
        let mut state = inner.lock();
        state.friends_saves.take_waiting(Instant::now());
        state.unsaved_book.take()
    };
    match book {
        Some(book) => save_friends(inner, book),
        None => {
            // After any write asked for before, which may write a newer book: only if the
            // last write still failed then. Not one that takes the place of a write waiting.
            let store = inner.store.clone();
            let unsaved = inner.unsaved_friends.clone();
            inner.writer.after(move || {
                let book = unsaved.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(book) = book {
                    write_friends(&store, &unsaved, book);
                }
            });
        }
    }
}

/// Writes `book` in turn.
fn save_friends(inner: &Inner, book: FriendBook) {
    let store = inner.store.clone();
    let unsaved = inner.unsaved_friends.clone();
    inner.writer.soon(writer::File::Friends, move || {
        write_friends(&store, &unsaved, book);
    });
}

/// Writes `book`. One that cannot be written (a file held on Windows, say) is kept in
/// `unsaved` until another is, and written again as the core stops: a friend added just
/// before quitting is not lost with it.
fn write_friends(store: &Store, unsaved: &Mutex<Option<FriendBook>>, book: FriendBook) {
    let written = store.save_friends(&book);
    let mut unsaved = unsaved.lock().unwrap_or_else(|e| e.into_inner());
    match written {
        Ok(()) => *unsaved = None,
        Err(e) => {
            tracing::warn!("cannot save friends: {e:#}");
            *unsaved = Some(book);
        }
    }
}

/// Forgets the animations and profiles of people no longer friends nor members of any group
/// here, in a moment: a burst of changes (a group left, its members going) is looked at once.
fn forget_gone_soon(inner: &Arc<Inner>) {
    if std::mem::replace(&mut inner.lock().forgetting, true) {
        return;
    }
    let inner = Arc::downgrade(inner);
    tokio::spawn(async move {
        tokio::time::sleep(FORGET_GONE_AFTER).await;
        if let Some(inner) = inner.upgrade() {
            inner.lock().forgetting = false;
            forget_gone(&inner).await;
        }
    });
}

/// How long [`forget_gone_soon`] waits.
const FORGET_GONE_AFTER: std::time::Duration = std::time::Duration::from_secs(2);

async fn forget_gone(inner: &Arc<Inner>) {
    let (Ok(Some(book)), Ok(logs)) = (inner.node.friends().await, inner.node.groups().await) else {
        return;
    };
    // Not those of a group this device left, which runs on only to deliver the leave.
    let me = inner.identity.public_key();
    let members: HashSet<DevicePublicKey> = logs
        .iter()
        .filter(|group| group.state.is_member(&me))
        .flat_map(|group| group.state.members.keys().copied())
        .collect();
    let (animations, profiles) = {
        let mut state = inner.lock();
        let before = (state.animations.len(), state.profiles.len());
        state
            .animations
            .retain(|(device, _), _| members.contains(device) || book.friends.contains_key(device));
        state.profiles.retain(|device, _| members.contains(device));
        (
            (state.animations.len() < before.0)
                .then(|| state.animations.values().cloned().collect::<Vec<_>>()),
            state.profiles.len() < before.1,
        )
    };
    if let Some(animations) = animations {
        save_animations(inner, animations, false);
    }
    if profiles {
        save_profiles(inner);
    }
}

/// Writes the members' profiles now, or with the rest of the burst (see saves.rs).
fn save_profiles_soon(inner: &Arc<Inner>) {
    let when = inner.lock().profiles_saves.changed(Instant::now());
    match when {
        saves::When::Now => save_profiles(inner),
        saves::When::In(wait) => {
            let inner = Arc::downgrade(inner);
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                if let Some(inner) = inner.upgrade() {
                    save_waiting_profiles(&inner);
                }
            });
        }
        saves::When::Waiting => {}
    }
}

/// Writes the members' profiles if a write waits.
pub(crate) fn save_waiting_profiles(inner: &Inner) {
    if inner.lock().profiles_saves.take_waiting(Instant::now()) {
        save_profiles(inner);
    }
}

fn save_profiles(inner: &Inner) {
    let profiles: Vec<Profile> = inner.lock().profiles.values().cloned().collect();
    let store = inner.store.clone();
    inner.writer.soon(writer::File::Profiles, move || {
        if let Err(e) = store.save_member_profiles(&profiles) {
            tracing::warn!("cannot save the members' profiles: {e:#}");
        }
    });
}

/// Writes the others' animations, kept for the next start. One more of them (up to
/// [`MAX_ANIMATIONS`] of half a megabyte each) is written only while the disk has room for
/// it past what it keeps free, as a download is: when it has not, the file stays as it was
/// and the animations are shown from memory, and from the network again after a restart.
/// Fewer (the animations of those gone) are always written: that frees room in the end, and
/// leaves nothing of theirs behind.
fn save_animations(inner: &Arc<Inner>, animations: Vec<Animation>, more: bool) {
    let store = inner.store.clone();
    let weak = Arc::downgrade(inner);
    inner.writer.soon(writer::File::Animations, move || {
        let saved = if more {
            store.save_animations_holding(&animations, |bytes, dir| {
                // Written as the core goes (its last writes): unchecked then, as before.
                let Some(inner) = weak.upgrade() else {
                    return Ok(None);
                };
                crate::shares::hold_disk(
                    &inner,
                    bytes,
                    dir,
                    "not enough free space for the animations",
                )
                .map(Some)
            })
        } else {
            store.save_animations(&animations)
        };
        if let Err(e) = saved {
            tracing::warn!("cannot save the animations: {e:#}");
        }
    });
}

async fn handle(inner: &Arc<Inner>, event: NodeEvent) {
    let now = now_ms();
    match event {
        NodeEvent::Listening(_) => {}
        NodeEvent::ExternalAddress(address) => inner.emit(CoreEvent::Address(address)),
        NodeEvent::Reached { address, device } => handle_reached(inner, address, device),
        NodeEvent::PortChangesPerDestination => inner.emit(CoreEvent::HardNat),
        NodeEvent::Info(text) => inner.emit(CoreEvent::Info(text)),
        NodeEvent::OtherSession => inner.emit(CoreEvent::OtherSession),
        NodeEvent::Resync => resync(inner).await,
        NodeEvent::SignalsLost { group, from } => {
            inner.emit(CoreEvent::SignalsLost { group, from })
        }
        NodeEvent::LevelSeen { device, level } => handle_level_seen(inner, device, level),
        NodeEvent::MemberConnected {
            group,
            device,
            path,
            ..
        } => handle_member_connected(inner, group, device, path).await,
        NodeEvent::MemberDisconnected { group, device, .. } => {
            handle_member_disconnected(inner, group, device)
        }
        NodeEvent::Room {
            group,
            voice,
            change,
        } => handle_room(inner, now, group, voice, change).await,
        // A call's group is never saved, and a chat's is kept with its chat.
        NodeEvent::GroupChanged(group) => handle_group_changed(inner, group).await,
        NodeEvent::JoinAsked {
            group,
            device,
            name,
        } => handle_join_asked(inner, now, group, device, name),
        NodeEvent::JoinAnswered { group, device } => {
            inner.lock().join_asks.remove(&(group, device));
            inner.emit(CoreEvent::JoinAsksChanged);
        }
        NodeEvent::JoinWaiting { group } => handle_join_waiting(inner, group),
        NodeEvent::JoinDeclined { group } => handle_join_declined(inner, group).await,
        NodeEvent::MustUpdateToJoin {
            group,
            device,
            name,
        } => inner.emit(CoreEvent::MustUpdateToJoin {
            group,
            device,
            name,
        }),
        NodeEvent::UpdateToJoin { group } => handle_update_to_join(inner, group),
        NodeEvent::JoinExpired { group } => handle_join_expired(inner, group).await,
        NodeEvent::Joined { group, name } => handle_joined(inner, group, name).await,
        NodeEvent::Removed { group, log } => handle_removed(inner, group, log).await,
        NodeEvent::GroupMoved { from, log } => handle_group_moved(inner, from, log).await,
        NodeEvent::MoveRefused { group } => {
            tracing::warn!("{group:?} moved to a log that is not the group, or nobody has");
            // Whoever may do something about it is offered it now (see `Core::groups`).
            inner.emit(CoreEvent::GroupsChanged);
        }
        NodeEvent::MemberProfile { profile } => handle_member_profile(inner, profile),
        NodeEvent::Animation { animation } => handle_animation(inner, animation),
        NodeEvent::Signal {
            group,
            from,
            payload,
        } => inner.emit(CoreEvent::Signal {
            group,
            from,
            payload,
        }),
        NodeEvent::FriendRequest { profile } => {
            inner.emit(CoreEvent::FriendRequest { profile });
            inner.emit(CoreEvent::FriendsChanged);
        }
        NodeEvent::FriendRequestSent { device, name } => {
            inner.emit(CoreEvent::FriendRequestSent { device, name });
            inner.emit(CoreEvent::FriendsChanged);
        }
        NodeEvent::FriendRequestFailed(reason) => {
            inner.emit(CoreEvent::FriendRequestFailed(reason))
        }
        NodeEvent::FriendAdded { profile } => {
            inner.emit(CoreEvent::FriendAdded { profile });
            inner.emit(CoreEvent::FriendsChanged);
        }
        NodeEvent::FriendOnline {
            device,
            path,
            hidden,
            ..
        } => handle_friend_online(inner, now, device, path, hidden),
        NodeEvent::FriendOffline { device } => handle_friend_offline(inner, now, device).await,
        NodeEvent::Call { from, message } => calls::on_call(inner, from, message).await,
        NodeEvent::CallUndelivered { to, call, refused } => {
            calls::on_undelivered(inner, to, call, refused).await
        }
        NodeEvent::FriendStatus {
            device,
            in_room,
            group,
            hidden,
            away,
        } => handle_friend_status(inner, now, device, in_room, group, hidden, away),
        NodeEvent::MemberPresence {
            device,
            hidden,
            away,
        } => handle_member_presence(inner, device, hidden, away),
        NodeEvent::FriendsChanged => handle_friends_changed(inner).await,
        NodeEvent::DirectOffered { log, by } => direct::on_offered(inner, log, by).await,
        NodeEvent::Typing {
            group,
            voice,
            from,
            typing,
        } => match (direct::friend_of(inner, &group), voice) {
            (Some(friend), _) if friend == from => {
                inner.emit(CoreEvent::DirectTyping { friend, typing })
            }
            (None, Some(voice)) => inner.emit(CoreEvent::Typing {
                group,
                voice,
                from,
                typing,
            }),
            _ => {}
        },
        NodeEvent::Direct {
            group,
            from,
            payloads,
        } => direct::on_messages(inner, group, from, payloads).await,
        NodeEvent::TakenOut {
            group,
            voice,
            by,
            barrier,
        } => handle_taken_out(inner, group, voice, by, barrier),
        NodeEvent::InvitationDeclined { group, device } => {
            handle_invitation_declined(inner, group, device).await
        }
        NodeEvent::GroupOffered { log, by, continues } => {
            handle_group_offered(inner, now, log, by, continues).await
        }
    }
}

/// Keeps an address a device was reached at, for the next start.
fn handle_reached(inner: &Arc<Inner>, address: fogata_net::Multiaddr, device: DevicePublicKey) {
    inner.lock().meta.note_reached(
        address.to_string(),
        hex::encode(device.as_bytes()),
        now_ms(),
    );
    inner.save_meta();
}

/// Keeps the capability level a device's copy said it judges at.
fn handle_level_seen(inner: &Arc<Inner>, device: DevicePublicKey, level: u32) {
    let store = inner.store.clone();
    inner.writer.after(move || {
        if let Err(e) = store.note_level(&device, level) {
            tracing::warn!("cannot keep a capability level: {e:#}");
        }
    });
}

/// A member of a group connected, or its path changed.
async fn handle_member_connected(
    inner: &Arc<Inner>,
    group: GroupId,
    device: DevicePublicKey,
    path: Path,
) {
    if direct::on_member_connected(inner, group, device).await {
        return;
    }
    inner
        .lock()
        .online
        .entry(group)
        .or_default()
        .insert(device, path.clone());
    inner.emit(CoreEvent::MemberConnected {
        group,
        device,
        path,
    });
    inner.emit(CoreEvent::GroupsChanged);
}

/// A member of a group is no longer connected.
fn handle_member_disconnected(inner: &Arc<Inner>, group: GroupId, device: DevicePublicKey) {
    if direct::on_member_disconnected(inner, group, device) {
        return;
    }
    {
        let mut state = inner.lock();
        if let Some(online) = state.online.get_mut(&group) {
            online.remove(&device);
        }
        state.forget_away_if_gone(&device);
    }
    inner.emit(CoreEvent::MemberDisconnected { group, device });
    inner.emit(CoreEvent::GroupsChanged);
}

/// A change in one of a group's voice rooms.
async fn handle_room(
    inner: &Arc<Inner>,
    now: u64,
    group: GroupId,
    voice: fogata_net::VoiceRoomId,
    change: RoomChange,
) {
    let call = inner.is_call(group);
    if call {
        match &change {
            RoomChange::Left { device, .. } => calls::on_left(inner, group, *device).await,
            RoomChange::Joined { device, nick } => {
                calls::on_joined(inner, group, *device, nick).await;
            }
            _ => {}
        }
    }
    if !call && matches!(change, RoomChange::Opened { .. } | RoomChange::Closed) {
        inner
            .lock()
            .meta
            .last_room
            .insert(hex::encode(group.as_bytes()), now);
        inner.save_meta();
    }
    let home = matches!(
        change,
        RoomChange::Opened { .. }
            | RoomChange::Closed
            | RoomChange::Joined { .. }
            | RoomChange::Left { .. }
    );
    inner.emit(CoreEvent::Room {
        group,
        voice,
        change,
    });
    if home {
        inner.emit(CoreEvent::GroupsChanged);
    }
}

/// A group's log changed.
async fn handle_group_changed(inner: &Arc<Inner>, group: GroupId) {
    if direct::on_group_changed(inner, group).await {
        return;
    }
    if inner.is_call(group) {
        calls::on_group_changed(inner, group).await;
    } else {
        inner.save_group(group).await;
    }
    // A member may have gone.
    forget_gone_soon(inner);
    inner.emit(CoreEvent::GroupsChanged);
}

/// A device asks a manager here to be let in with an invite.
fn handle_join_asked(
    inner: &Arc<Inner>,
    now: u64,
    group: GroupId,
    device: DevicePublicKey,
    name: String,
) {
    inner
        .lock()
        .join_asks
        .insert((group, device), (name.clone(), now));
    inner.emit(CoreEvent::JoinAsked {
        group,
        device,
        name,
    });
}

/// A manager asks its person about this device's join.
fn handle_join_waiting(inner: &Arc<Inner>, group: GroupId) {
    let name = inner
        .lock()
        .joining
        .get(&group)
        .cloned()
        .unwrap_or_default();
    inner.emit(CoreEvent::JoinWaiting { group, name });
}

/// A manager said no to this device's join.
async fn handle_join_declined(inner: &Arc<Inner>, group: GroupId) {
    let Some(name) = inner.lock().joining.remove(&group) else {
        return;
    };
    inner.forget_join(group);
    let _ = inner.node.drop_group(group).await;
    inner.emit(CoreEvent::JoinDeclined { group, name });
}

/// This copy must be updated before the group it joins lets it in.
fn handle_update_to_join(inner: &Arc<Inner>, group: GroupId) {
    let Some(name) = inner.lock().joining.get(&group).cloned() else {
        return;
    };
    inner.emit(CoreEvent::UpdateToJoin { group, name });
}

/// The invite ran out before this device was let in.
async fn handle_join_expired(inner: &Arc<Inner>, group: GroupId) {
    let Some(name) = inner.lock().joining.remove(&group) else {
        return;
    };
    inner.forget_join(group);
    let _ = inner.node.drop_group(group).await;
    inner.emit(CoreEvent::Notice(format!(
        "The invitation to “{name}” ran out before someone in the group let you in. \
         Ask for a new one."
    )));
}

/// This device was let into a group.
async fn handle_joined(inner: &Arc<Inner>, group: GroupId, name: String) {
    if !inner.is_call(group) {
        // The log the manager sent replaces an invitation kept under the same id:
        // the group is joined, and runs at the next start too.
        inner.save_group(group).await;
        let store = inner.store.clone();
        inner.writer.after(move || {
            // Kept, the invitation would be tried again at the next start.
            if let Err(e) = store.set_pending(&hex::encode(group.as_bytes()), None) {
                tracing::warn!("cannot forget the invitation of a group joined: {e:#}");
            }
        });
    }
    inner.lock().joining.remove(&group);
    inner.forget_join(group);
    inner.emit(CoreEvent::Joined { group, name });
    inner.emit(CoreEvent::GroupsChanged);
}

/// Group `from` moved to the new log `log`, which this device runs now: it is saved under
/// the old one's local name, and the old one is no longer shown. The old one runs on,
/// writing nothing, until a start after `MOVED_RUNS_MS`.
async fn handle_group_moved(inner: &Arc<Inner>, from: GroupId, log: fogata_state::GroupLog) {
    // Followed while an invitation to it came (an offer taken just before), or followed on
    // from an invitation (a line of moves followed while one held): it waits for the
    // person after all. Done here, in the order events come, so nothing of the new log is
    // saved meanwhile.
    if inner.store.waits_for_yes(&log) || inner.store.is_pending(&from) {
        tracing::info!("{from:?} moved to or from an invitation here: held until it is taken");
        if let Err(e) = inner.node.hold_move(from, log.group_id()).await {
            tracing::warn!("cannot hold the move of {from:?}: {e:#}");
        }
        return;
    }
    let store = inner.store.clone();
    // The list changes once the new log has the group's name. Only the sender and the
    // node's handle are held, so the core never ends on the writer's thread.
    let events = inner.events.clone();
    let node = inner.node.clone();
    let runtime = tokio::runtime::Handle::current();
    inner.writer.after(move || {
        match store.record_move_giving_way(&from, &log, now_ms()) {
            // A new log of a move that lost to this one (made here, or followed before this
            // one came) is no group any more: not run either, though the node may run it
            // (listed at this start, or followed then).
            Ok((_, Some(lost))) => {
                runtime.spawn(async move {
                    if let Err(e) = node.drop_group(lost).await {
                        tracing::warn!("cannot stop the log of a move that gave way: {e:#}");
                    }
                });
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("cannot save the group {from:?} moved to: {e:#}"),
        }
        let _ = events.send(CoreEvent::GroupsChanged);
    });
}

/// This device was taken out of a group.
async fn handle_removed(inner: &Arc<Inner>, group: GroupId, log: fogata_state::GroupLog) {
    if direct::on_removed(inner, group).await {
        return;
    }
    inner.shared.clear_group(group);
    let name = log.shared_state().name.clone();
    // The log stays, to tell this group if this device is added again; its pictures
    // and its members' go.
    let store = inner.store.clone();
    let saved = name.clone();
    inner.writer.after(move || {
        if let Err(e) = store.save_group_log(&log, &saved) {
            tracing::warn!("cannot save group {group:?}: {e:#}");
        }
        store.forget_group_pictures(&group);
    });
    forget_gone_soon(inner);
    inner.lock().online.remove(&group);
    inner.emit(CoreEvent::Removed { group, name });
    inner.emit(CoreEvent::GroupsChanged);
}

/// A member's profile.
fn handle_member_profile(inner: &Arc<Inner>, profile: Profile) {
    let newer = {
        let mut state = inner.lock();
        let newer = state
            .profiles
            .get(&profile.device)
            .is_none_or(|p| p.version_ms < profile.version_ms);
        if newer {
            state.profiles.insert(profile.device, profile);
        }
        newer
    };
    if newer {
        // Kept for the next start: shown while the member is away too.
        save_profiles_soon(inner);
        inner.emit(CoreEvent::GroupsChanged);
    }
}

/// A friend's or member's animation.
fn handle_animation(inner: &Arc<Inner>, animation: Animation) {
    if animation.device == inner.identity.public_key() {
        return;
    }
    let key = (animation.device, animation.of);
    let device = animation.device;
    let saved = {
        let mut state = inner.lock();
        if state
            .animations
            .get(&key)
            .is_some_and(|a| a.version_ms >= animation.version_ms)
        {
            return;
        }
        state.animations.insert(key, animation);
        // Bounded: the oldest go first past it.
        while state.animations.len() > MAX_ANIMATIONS {
            let oldest = state
                .animations
                .iter()
                .min_by_key(|(_, a)| a.version_ms)
                .map(|(k, _)| *k);
            if let Some(oldest) = oldest {
                state.animations.remove(&oldest);
            }
        }
        state.animations.values().cloned().collect::<Vec<_>>()
    };
    // Kept for the next start: shown while the friend or member is away too.
    save_animations(inner, saved, true);
    inner.emit(CoreEvent::Animation { device });
}

/// A friend came online, or its path changed.
fn handle_friend_online(
    inner: &Arc<Inner>,
    now: u64,
    device: DevicePublicKey,
    path: Path,
    hidden: bool,
) {
    {
        let mut state = inner.lock();
        state.friends_online.insert(device, path);
        if hidden {
            state.hidden.insert(device);
        } else {
            state.hidden.remove(&device);
            state
                .meta
                .last_seen
                .insert(hex::encode(device.as_bytes()), now);
        }
    }
    inner.save_meta();
    inner.emit(CoreEvent::FriendOnline { device });
    inner.emit(CoreEvent::FriendsChanged);
}

/// A friend went offline.
async fn handle_friend_offline(inner: &Arc<Inner>, now: u64, device: DevicePublicKey) {
    {
        let mut state = inner.lock();
        state.friends_online.remove(&device);
        state.friend_rooms.remove(&device);
        state.forget_away_if_gone(&device);
        // One that appeared offline was last seen when it hid.
        if !state.hidden.contains(&device) {
            state
                .meta
                .last_seen
                .insert(hex::encode(device.as_bytes()), now);
        }
    }
    inner.save_meta();
    inner.emit(CoreEvent::FriendOffline { device });
    inner.emit(CoreEvent::FriendsChanged);
    calls::on_offline(inner, device).await;
}

/// A friend's status: in a room, hidden or away.
fn handle_friend_status(
    inner: &Arc<Inner>,
    now: u64,
    device: DevicePublicKey,
    in_room: bool,
    group: Option<GroupId>,
    hidden: bool,
    away: bool,
) {
    let (seen, away) = {
        let mut state = inner.lock();
        // Hiding looks like going offline, and showing again like coming back.
        let seen = state.hidden.contains(&device) != hidden;
        if seen {
            state
                .meta
                .last_seen
                .insert(hex::encode(device.as_bytes()), now);
        }
        if hidden {
            state.hidden.insert(device);
        } else {
            state.hidden.remove(&device);
        }
        if in_room && !hidden {
            state.friend_rooms.insert(device, group);
        } else {
            state.friend_rooms.remove(&device);
        }
        // A friend that is a member too shows as away in the groups' lists.
        let away = if away {
            state.away.insert(device)
        } else {
            state.away.remove(&device)
        };
        (seen, away)
    };
    if seen {
        inner.save_meta();
    }
    if away {
        inner.emit(CoreEvent::GroupsChanged);
    }
    inner.emit(CoreEvent::FriendsChanged);
}

/// A member's presence: hidden, away or neither.
fn handle_member_presence(inner: &Arc<Inner>, device: DevicePublicKey, hidden: bool, away: bool) {
    let changed = {
        let mut state = inner.lock();
        let hidden = if hidden {
            state.hidden.insert(device)
        } else {
            state.hidden.remove(&device)
        };
        let away = if away {
            state.away.insert(device)
        } else {
            state.away.remove(&device)
        };
        hidden || away
    };
    if changed {
        inner.emit(CoreEvent::GroupsChanged);
        inner.emit(CoreEvent::FriendsChanged);
    }
}

/// The friend book changed.
async fn handle_friends_changed(inner: &Arc<Inner>) {
    // A friend may have gone.
    forget_gone_soon(inner);
    // The book is read once for all of these, and handed to the write, not copied
    // (it carries every friend's picture and banner). A burst of changes is one
    // event by then: the node's queue keeps only the latest.
    if let Ok(Some(book)) = inner.node.friends().await {
        direct::on_friends_changed(inner, &book).await;
        calls::on_friends_changed(inner, &book).await;
        save_friends_soon(inner, book);
    }
    inner.emit(CoreEvent::FriendsChanged);
}

/// This device was taken out of a group's voice room.
fn handle_taken_out(
    inner: &Arc<Inner>,
    group: GroupId,
    voice: fogata_net::VoiceRoomId,
    by: Option<DevicePublicKey>,
    barrier: Option<fogata_net::Barrier>,
) {
    inner.shared.clear_group(group);
    inner.in_media_room(group, false);
    inner.emit(CoreEvent::TakenOut {
        group,
        voice,
        by,
        barrier,
    });
    inner.emit(CoreEvent::GroupsChanged);
}

/// A friend declined an invitation to a group.
async fn handle_invitation_declined(inner: &Arc<Inner>, group: GroupId, device: DevicePublicKey) {
    let Ok(Some(log)) = inner.node.group(group).await else {
        return;
    };
    let book = inner.node.friends().await.ok().flatten();
    let who = book
        .and_then(|b| b.friends.get(&device).map(|f| f.profile.name.clone()))
        .or_else(|| inner.lock().profiles.get(&device).map(|p| p.name.clone()))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| device.short_fingerprint());
    inner.emit(CoreEvent::InvitationDeclined {
        group,
        name: log.state().name,
        device,
        who,
    });
}

/// A friend offered a group's log.
async fn handle_group_offered(
    inner: &Arc<Inner>,
    now: u64,
    log: fogata_state::GroupLog,
    by: DevicePublicKey,
    continues: Option<GroupId>,
) {
    let group = log.group_id();
    let name = log.state().name;
    // Being joined with an invite: only the log a manager sends counts.
    if inner.lock().joining.contains_key(&group) {
        tracing::info!("a friend offered a group this device is joining; ignored");
        return;
    }
    // Run here already, not listed yet: the new log of a group that moved, followed just
    // now, which core lists in the group's place; not an invitation.
    if !inner.store.lists_group(&group) && matches!(inner.node.group(group).await, Ok(Some(_))) {
        tracing::info!("a friend offered a group this device follows a move into; ignored");
        return;
    }
    let offered = inner.store.save_offered_group(&log, &by);
    // Kept with the invitation: what it goes on from is shown, and once taken, this device
    // offers it on to the other members of that group.
    if let (Ok(Offered::Pending(_)), Some(from)) = (&offered, continues)
        && let Err(e) = inner.store.note_continues(&group, &from)
    {
        tracing::warn!("cannot note what group {group:?} goes on from: {e:#}");
    }
    match offered {
        // Listed with the others either way; announced once a minute at most.
        Ok(Offered::Pending(_)) if inner.offer_noticed(by, now) => {
            inner.emit(CoreEvent::GroupInvited { group, name, by })
        }
        Ok(Offered::Pending(_)) => {}
        // Already accepted here (an older copy of the log): nothing to ask.
        Ok(Offered::Accepted(_)) => {}
        // Its removal here was undone: it never stopped being a member, and runs the
        // group again at once.
        Ok(Offered::Restored(name)) => match inner.store.load_log_of(&group) {
            Ok(log) => {
                if let Err(e) = inner.node.add_group(GroupSetup::Member(log)).await {
                    tracing::warn!("cannot run group {group:?} again: {e:#}");
                    return;
                }
                inner.emit(CoreEvent::Joined { group, name });
            }
            Err(e) => tracing::warn!("cannot read group {group:?}: {e:#}"),
        },
        // Declined here: the friend gets the leave, so it stops offering the group.
        Ok(Offered::Declined(leave)) => {
            if let Some(leave) = leave {
                let DeclineLeave { leave, admission } = *leave;
                let _ = inner
                    .node
                    .give_entries(vec![by], vec![leave], Some(admission))
                    .await;
            }
            return;
        }
        Err(e) => tracing::warn!("cannot save group {group:?}: {e:#}"),
    }
    inner.emit(CoreEvent::GroupsChanged);
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use fogata_crypto::GroupId;
    use fogata_state::FIRST_ROOM;

    use super::*;
    use crate::{Core, NetOptions};

    impl EventSource<u32> for tokio::sync::mpsc::UnboundedReceiver<u32> {
        fn next(&mut self) -> impl std::future::Future<Output = Option<u32>> + Send {
            self.recv()
        }
    }

    /// A friend book that could not be written is kept, and goes at the next write of it
    /// (as the core stops): the friend added just before is not lost.
    #[cfg(unix)]
    #[test]
    fn a_friend_book_not_written_is_kept_for_the_next_write() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("fogata-unsaved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(dir.clone()).unwrap();
        let (me, _) = store.identity().unwrap();
        let book = FriendBook::new(&me, "Ana", 1).unwrap();
        let unsaved = Mutex::new(None);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        write_friends(&store, &unsaved, book.clone());
        let refused = unsaved.lock().unwrap().is_some();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        if refused {
            assert!(store.friends().unwrap().is_none());
            let kept = unsaved.lock().unwrap().take().unwrap();
            write_friends(&store, &unsaved, kept);
        }
        assert!(unsaved.lock().unwrap().is_none());
        assert_eq!(store.friends().unwrap().unwrap().profile.name, "Ana");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A panic while one event is handled loses that event only: the ones after it are
    /// handled, and the end of the events is still told, so the app is never left waiting.
    #[tokio::test]
    async fn the_events_go_on_past_one_that_panics() {
        #[derive(Default)]
        struct Seen {
            events: Mutex<Vec<u32>>,
            ended: AtomicBool,
        }
        impl Pumped<u32> for Seen {
            async fn handle(self: Arc<Self>, event: u32) {
                assert_ne!(event, 1, "an event that cannot be handled");
                self.events.lock().unwrap().push(event);
            }
            fn ended(&self) {
                self.ended.store(true, Ordering::Relaxed);
            }
        }
        let seen = Arc::new(Seen::default());
        let (send, events) = tokio::sync::mpsc::unbounded_channel();
        for event in [0, 1, 2] {
            send.send(event).unwrap();
        }
        drop(send);
        let pumped = tokio::spawn(pump(Arc::downgrade(&seen), events)).await;
        assert!(pumped.is_ok(), "the events stopped at the panic");
        assert_eq!(*seen.events.lock().unwrap(), [0, 2]);
        assert!(seen.ended.load(Ordering::Relaxed));
    }

    /// Reading the rooms anew after the node dropped events keeps when a room was last seen
    /// open, which a dropped opening would have set: the room's start, never earlier than
    /// what was kept.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_resync_keeps_when_a_room_was_last_open() {
        let dir = std::env::temp_dir().join(format!("fogata-rooms-anew-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let options = NetOptions {
            listen_port: 0,
            use_dht: false,
            use_mdns: false,
            ..Default::default()
        };
        let (core, _events) = Core::start(dir.clone(), options).unwrap();
        let inner = core.inner.clone();
        let group = core.create_group("g", 0, &[]).await.unwrap();
        let quiet = core.create_group("q", 0, &[]).await.unwrap();
        let key = |g: &GroupId| hex::encode(g.as_bytes());
        // A room opened here.
        inner
            .node
            .join_room(group, FIRST_ROOM, "Ana".into())
            .await
            .unwrap();
        let started = loop {
            if let Some(room) = inner.node.room(group, FIRST_ROOM).await.unwrap() {
                break room.started_ms;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        // The opening told, then taken back as if it had been dropped.
        while !inner.lock().meta.last_room.contains_key(&key(&group)) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        inner.lock().meta.last_room.remove(&key(&group));
        rooms_anew(&inner, [group, quiet].into_iter()).await;
        assert_eq!(
            inner.lock().meta.last_room.get(&key(&group)),
            Some(&started)
        );
        assert_eq!(inner.lock().meta.last_room.get(&key(&quiet)), None);
        // Later than the room's start: kept.
        inner.lock().meta.last_room.insert(key(&group), started + 5);
        rooms_anew(&inner, [group].into_iter()).await;
        assert_eq!(
            inner.lock().meta.last_room.get(&key(&group)),
            Some(&(started + 5))
        );
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the core shows for each of the node's events it takes without asking the network
    /// anything: written down before `handle` was split, to be shown the same after. The
    /// events about a group are of one this device is not in, as a group's can be on their
    /// way while it goes.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_node_event_is_shown_as_before() {
        use fogata_crypto::DeviceIdentity;
        use fogata_friends::{Animated, Avatar};
        use fogata_net::PeerId;
        let dir = std::env::temp_dir().join(format!("fogata-events-shown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let options = NetOptions {
            listen_port: 0,
            use_dht: false,
            use_mdns: false,
            ..Default::default()
        };
        let (core, mut events) = Core::start(dir.clone(), options).unwrap();
        let inner = core.inner.clone();
        // The kinds of what waits, past what the node says of its addresses meanwhile.
        let shown = |events: &mut crate::CoreEvents| {
            let mut kinds = Vec::new();
            while let Ok(event) = events.try_recv() {
                let kind = format!("{event:?}");
                let kind = kind
                    .split(|c: char| !c.is_alphanumeric())
                    .next()
                    .unwrap_or_default();
                if !matches!(kind, "Address" | "Info") {
                    kinds.push(kind.to_string());
                }
            }
            kinds
        };
        // What the start shows goes first.
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            if shown(&mut events).is_empty() {
                break;
            }
        }
        let ana = DeviceIdentity::generate().unwrap();
        let device = ana.public_key();
        let group = fogata_state::GroupLog::create(&ana, "g", 1)
            .unwrap()
            .group_id();
        let profile = Profile::sign(&ana, "Ana", Avatar::Preset(0), 5).unwrap();
        fn animation(identity: &DeviceIdentity) -> Animation {
            Animation::sign(identity, Animated::Photo, &[], Vec::new(), 5).unwrap()
        }
        let peer = PeerId::random();
        let address: fogata_net::Multiaddr = "/ip4/198.51.100.7/udp/4001/quic-v1".parse().unwrap();
        let cases = vec![
            (NodeEvent::PortChangesPerDestination, vec!["HardNat"]),
            (NodeEvent::OtherSession, vec!["OtherSession"]),
            (
                NodeEvent::SignalsLost {
                    group,
                    from: device,
                },
                vec!["SignalsLost"],
            ),
            (
                NodeEvent::MemberConnected {
                    group,
                    device,
                    peer,
                    path: Path::Direct,
                    address,
                },
                vec!["MemberConnected", "GroupsChanged"],
            ),
            (
                NodeEvent::MemberDisconnected {
                    group,
                    device,
                    peer,
                },
                vec!["MemberDisconnected", "GroupsChanged"],
            ),
            (
                NodeEvent::TakenOut {
                    group,
                    voice: FIRST_ROOM,
                    by: None,
                    barrier: None,
                },
                vec!["TakenOut", "GroupsChanged"],
            ),
            (
                NodeEvent::JoinAsked {
                    group,
                    device,
                    name: "Ana".into(),
                },
                vec!["JoinAsked"],
            ),
            (
                NodeEvent::JoinAnswered { group, device },
                vec!["JoinAsksChanged"],
            ),
            (NodeEvent::JoinWaiting { group }, vec!["JoinWaiting"]),
            (NodeEvent::JoinDeclined { group }, vec![]),
            (
                NodeEvent::MustUpdateToJoin {
                    group,
                    device,
                    name: "Ana".into(),
                },
                vec!["MustUpdateToJoin"],
            ),
            (NodeEvent::UpdateToJoin { group }, vec![]),
            (NodeEvent::JoinExpired { group }, vec![]),
            (
                NodeEvent::MemberProfile {
                    profile: profile.clone(),
                },
                vec!["GroupsChanged"],
            ),
            (
                NodeEvent::MemberProfile {
                    profile: profile.clone(),
                },
                vec![],
            ),
            (
                NodeEvent::Animation {
                    animation: animation(&inner.identity),
                },
                vec![],
            ),
            (
                NodeEvent::Animation {
                    animation: animation(&ana),
                },
                vec!["Animation"],
            ),
            (
                NodeEvent::Animation {
                    animation: animation(&ana),
                },
                vec![],
            ),
            (
                NodeEvent::Signal {
                    group,
                    from: device,
                    payload: vec![1],
                },
                vec!["Signal"],
            ),
            (
                NodeEvent::FriendRequest {
                    profile: profile.clone(),
                },
                vec!["FriendRequest", "FriendsChanged"],
            ),
            (
                NodeEvent::FriendRequestSent {
                    device,
                    name: "Ana".into(),
                },
                vec!["FriendRequestSent", "FriendsChanged"],
            ),
            (
                NodeEvent::FriendRequestFailed("no".into()),
                vec!["FriendRequestFailed"],
            ),
            (
                NodeEvent::FriendAdded {
                    profile: profile.clone(),
                },
                vec!["FriendAdded", "FriendsChanged"],
            ),
            (
                NodeEvent::FriendOnline {
                    device,
                    peer,
                    path: Path::Direct,
                    hidden: false,
                },
                vec!["FriendOnline", "FriendsChanged"],
            ),
            (
                NodeEvent::FriendStatus {
                    device,
                    in_room: false,
                    group: None,
                    hidden: false,
                    away: true,
                },
                vec!["GroupsChanged", "FriendsChanged"],
            ),
            (
                NodeEvent::MemberPresence {
                    device,
                    hidden: false,
                    away: false,
                },
                vec!["GroupsChanged", "FriendsChanged"],
            ),
            (
                NodeEvent::MemberPresence {
                    device,
                    hidden: false,
                    away: false,
                },
                vec![],
            ),
            (
                NodeEvent::FriendOffline { device },
                vec!["FriendOffline", "FriendsChanged"],
            ),
            (
                NodeEvent::Typing {
                    group,
                    voice: Some(FIRST_ROOM),
                    from: device,
                    typing: true,
                },
                vec!["Typing"],
            ),
            (
                NodeEvent::Typing {
                    group,
                    voice: None,
                    from: device,
                    typing: true,
                },
                vec![],
            ),
            (NodeEvent::InvitationDeclined { group, device }, vec![]),
        ];
        let mut found = Vec::new();
        let mut expected = Vec::new();
        for (event, shows) in cases {
            let name = format!("{event:?}");
            let name = name
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or_default()
                .to_string();
            handle(&inner, event).await;
            found.push((name.clone(), shown(&mut events)));
            expected.push((
                name,
                shows.into_iter().map(String::from).collect::<Vec<_>>(),
            ));
        }
        assert_eq!(found, expected);
        // What the events kept.
        {
            let state = inner.lock();
            assert!(state.join_asks.is_empty());
            assert!(state.profiles.contains_key(&device));
            assert!(!state.friends_online.contains_key(&device));
            assert!(!state.away.contains(&device));
        }
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A read that fails (an answer lost to a panic in the node's turn) is tried again, a
    /// few times, and then given up.
    #[tokio::test]
    async fn a_resync_reads_again_what_failed() {
        let tries = [std::time::Duration::from_millis(1); 3];
        let count = std::sync::atomic::AtomicU32::new(0);
        let read = || {
            let n = count.fetch_add(1, Ordering::Relaxed);
            async move { if n < 2 { Err(()) } else { Ok(n) } }
        };
        assert_eq!(read_again(tries, read).await, Some(2));
        let never = || async { Err::<(), ()>(()) };
        assert_eq!(read_again(tries, never).await, None);
    }

    /// A group with a move in its log, the new log made by Ana, for Bea's core at `dir`.
    fn moved_group(
        dir: &std::path::Path,
    ) -> (
        fogata_crypto::DeviceIdentity,
        GroupId,
        fogata_state::GroupLog,
    ) {
        use fogata_state::{GroupLog, Level};
        Core::create_profile(dir, "Bea", None).unwrap();
        let store = crate::Store::open(dir.to_path_buf()).unwrap();
        let (me, _) = store.identity().unwrap();
        let ana = fogata_crypto::DeviceIdentity::generate().unwrap();
        let t = crate::now_ms() - 10_000;
        let mut old = GroupLog::create(&ana, "Campfire", t).unwrap();
        old.add(&ana, me.public_key(), "Bea", t + 1).unwrap();
        old.raise_level(&ana, Level::Five, t + 2).unwrap();
        let new = old.new_log_for_move(&ana, t + 3).unwrap();
        old.move_to(&ana, &new, t + 4).unwrap();
        store.save_group_log(&old, "Our fire").unwrap();
        (ana, old.group_id(), new)
    }

    fn quiet() -> NetOptions {
        NetOptions {
            listen_port: 0,
            use_dht: false,
            use_mdns: false,
            ..Default::default()
        }
    }

    /// A move followed just as an invitation to its new log came: the new log waits for the
    /// person, so it stops running and the old group stays as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_followed_into_an_invitation_is_held() {
        let dir = std::env::temp_dir().join(format!("fogata-move-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (ana, old, new) = moved_group(&dir);
        let to = new.group_id();
        let (core, _events) = Core::start(dir.clone(), quiet()).unwrap();
        let inner = core.inner.clone();
        // The invitation, saved; the new log, run as if followed a moment before.
        inner
            .store
            .save_offered_group(&new, &ana.public_key())
            .unwrap();
        inner
            .node
            .add_group(GroupSetup::Member(new.clone()))
            .await
            .unwrap();
        handle(
            &inner,
            NodeEvent::GroupMoved {
                from: old,
                log: new,
            },
        )
        .await;
        let mut runs = true;
        for _ in 0..100 {
            runs = matches!(inner.node.group(to).await, Ok(Some(_)));
            if !runs {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(!runs);
        assert!(matches!(inner.node.group(old).await, Ok(Some(_))));
        let stored = inner.store.groups().unwrap();
        let was = (stored.iter())
            .find(|g| g.group_id == hex::encode(old.as_bytes()))
            .unwrap();
        assert!(was.moved.is_none());
        assert!((stored.iter()).any(|g| g.group_id == hex::encode(to.as_bytes()) && g.pending));
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A friend's offer of a log this device runs without listing it (the new log of a
    /// group it follows a move into, listed in a moment) is not an invitation.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_offer_of_a_log_run_here_is_not_an_invitation() {
        let dir = std::env::temp_dir().join(format!("fogata-offer-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Core::create_profile(&dir, "Bea", None).unwrap();
        let (core, _events) = Core::start(dir.clone(), quiet()).unwrap();
        let inner = core.inner.clone();
        let (me, _) = inner.store.identity().unwrap();
        let ana = fogata_crypto::DeviceIdentity::generate().unwrap();
        let mut log = fogata_state::GroupLog::create(&ana, "Campfire", 1).unwrap();
        log.add(&ana, me.public_key(), "Bea", 2).unwrap();
        let group = log.group_id();
        inner
            .node
            .add_group(GroupSetup::Member(log.clone()))
            .await
            .unwrap();
        while !matches!(inner.node.group(group).await, Ok(Some(_))) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        handle(
            &inner,
            NodeEvent::GroupOffered {
                log,
                by: ana.public_key(),
                continues: None,
            },
        )
        .await;
        assert!(!inner.store.lists_group(&group));
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A move followed on from an invitation (a line of moves followed while the first was
    /// held) is held too: the log after the invitation stops running.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_followed_on_from_an_invitation_is_held() {
        let dir = std::env::temp_dir().join(format!("fogata-move-on-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (_, old, new) = moved_group(&dir);
        let to = new.group_id();
        let (core, _events) = Core::start(dir.clone(), quiet()).unwrap();
        let inner = core.inner.clone();
        // The old group, an invitation itself here; the new log, run as if followed.
        inner
            .store
            .set_pending(&hex::encode(old.as_bytes()), Some("someone".into()))
            .unwrap();
        inner
            .node
            .add_group(GroupSetup::Member(new.clone()))
            .await
            .unwrap();
        handle(
            &inner,
            NodeEvent::GroupMoved {
                from: old,
                log: new,
            },
        )
        .await;
        let mut runs = true;
        for _ in 0..100 {
            runs = matches!(inner.node.group(to).await, Ok(Some(_)));
            if !runs {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(!runs);
        assert!(!inner.store.lists_group(&to));
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ana, who alone managed the group, lost her device: Bea goes on in a new one without
    /// her, listed here beside the old one, and noted as going on from it for the next
    /// start. One that Carlos made is an invitation that names him and the old group, and
    /// taken, it is noted the same.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_group_goes_on_without_its_only_manager() {
        use fogata_state::{Body, GroupLog};
        let dir = std::env::temp_dir().join(format!("fogata-go-on-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Core::create_profile(&dir, "Bea", None).unwrap();
        let store = crate::Store::open(dir.clone()).unwrap();
        let (me, _) = store.identity().unwrap();
        let ana = fogata_crypto::DeviceIdentity::generate().unwrap();
        let carlos = fogata_crypto::DeviceIdentity::generate().unwrap();
        let mut old = GroupLog::create(&ana, "Campfire", 1).unwrap();
        old.add(&ana, me.public_key(), "Bea", 2).unwrap();
        old.add(&ana, carlos.public_key(), "Carlos", 3).unwrap();
        (old.append(&ana, Body::SetManagers { first: Some(1) }, 4)).unwrap();
        store.save_group_log(&old, "Campfire").unwrap();
        drop(store);
        let from = old.group_id();
        let (core, _events) = Core::start(dir.clone(), quiet()).unwrap();
        let inner = core.inner.clone();

        assert!(core.continue_group(from, "Mine", &[]).await.is_err());
        let mine = (core.continue_group(from, "Mine", &[ana.public_key()]).await).unwrap();
        let mut names: Vec<_> = (core.groups().await.unwrap().into_iter())
            .map(|g| (g.name, g.members, g.rank))
            .collect();
        names.sort();
        assert_eq!(
            names,
            [("Campfire".into(), 3, 1), ("Mine".to_string(), 2, 0)]
        );
        assert_eq!(inner.store.continued().unwrap(), [(from, mine)]);

        let without = [ana.public_key()].into();
        let log = (old.new_log_to_continue(&carlos, "His", &without, 10)).unwrap();
        let his = log.group_id();
        let offer = NodeEvent::GroupOffered {
            log,
            by: carlos.public_key(),
            continues: Some(from),
        };
        handle(&inner, offer).await;
        let invited = core.group_invitations().await.unwrap();
        let [invited] = &invited[..] else {
            panic!("{} invitations", invited.len());
        };
        assert_eq!((invited.id, invited.by.name.as_str()), (his, "Carlos"));
        assert_eq!(invited.continues.as_deref(), Some("Campfire"));
        // Not one to offer on until it is taken.
        assert_eq!(inner.store.continued().unwrap(), [(from, mine)]);
        // With someone who was never in the group, it is not said to go on from it (audit
        // 22-Dec).
        let mut other = (old.new_log_to_continue(&carlos, "Not it", &without, 11)).unwrap();
        let dan = fogata_crypto::DeviceIdentity::generate().unwrap();
        other.add(&carlos, dan.public_key(), "Dan", 12).unwrap();
        let not_it = other.group_id();
        let offer = NodeEvent::GroupOffered {
            log: other,
            by: carlos.public_key(),
            continues: Some(from),
        };
        handle(&inner, offer).await;
        let invited = core.group_invitations().await.unwrap();
        let invited = invited.iter().find(|i| i.id == not_it).unwrap();
        assert_eq!((invited.members, &invited.continues), (3, &None));
        core.accept_group_invitation(his).await.unwrap();
        assert_eq!(
            inner.store.continued().unwrap(),
            [(from, mine), (from, his)]
        );
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
