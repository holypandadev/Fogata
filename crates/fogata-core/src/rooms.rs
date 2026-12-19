//! Being in a voice room: joining and leaving it, what is said and typed there, what the
//! screens show of it, and a call's signals and media bridge.

use std::{collections::HashMap, sync::atomic::Ordering};

use anyhow::{Result, bail};
use fogata_crypto::{DevicePublicKey, GroupId};
use fogata_state::{Barrier, FIRST_ROOM, KeptOut, VoiceRoomId};

use crate::{Core, FileView, MediaBridge, RoomState, now_ms, shares};

/// The folder of the data folder the node keeps the messages of rooms' shares in, past what
/// it holds of them in memory: sealed with a key of that run only, and emptied at start.
pub(crate) const SPILL_DIR: &str = "rooms";

/// The file of the data folder the node keeps this device's lines said in rooms in, those
/// that someone who was in the room lacks, sealed with the folder's key, until delivered, for
/// a day at most or until the next start after that (see fogata-net's node/kept.rs). It
/// stays on this computer: a move or a restore removes it, and a copy leaves it out.
pub(crate) const KEPT_LINES_FILE: &str = "room-lines.bin";

/// Removes the file of lines kept at `path`, and its temporary file, if they are there.
pub(crate) fn remove_kept_lines(path: &std::path::Path) {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    for path in [path.to_path_buf(), std::path::PathBuf::from(temp)] {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!("cannot remove {}: {e}", path.display());
            }
            _ => {}
        }
    }
}

/// A time to wait, in words: "58 min", "3 h", "2 days".
fn time_left(ms: u64) -> String {
    let minutes = ms.div_ceil(60_000).max(1);
    match minutes {
        ..60 => format!("{minutes} min"),
        60..1440 => format!("{} h", minutes.div_ceil(60)),
        _ => match minutes.div_ceil(1440) {
            1 => "1 day".into(),
            days => format!("{days} days"),
        },
    }
}

/// Where the media bridge listens: `127.0.0.1`, except on Windows, where a socket bound to a
/// network address (as WebRTC binds its sockets) cannot send to `127.0.0.1`. There it is the
/// address of the interface toward the internet, found by asking the system for a route to a
/// documentation address; nothing is sent. Other devices on that network can reach the port,
/// but the bridge drops every datagram whose source is not this address before its TURN
/// server reads it (`only_from` in fogata-media's bridge.rs).
fn bridge_host() -> std::net::IpAddr {
    use std::net::Ipv4Addr;
    if !cfg!(windows) {
        return Ipv4Addr::LOCALHOST.into();
    }
    fogata_media::bridge::default_route_ipv4()
        .unwrap_or(Ipv4Addr::LOCALHOST)
        .into()
}

impl Core {
    /// Enters a group's first voice room, starting a room there if nobody is in it. Only one
    /// room at a time: another room this device is in is left first.
    pub async fn join_room(&self, group: GroupId) -> Result<()> {
        self.join_voice_room(group, FIRST_ROOM, None).await
    }

    /// The same, with a nickname other than the profile name.
    pub async fn join_room_as(&self, group: GroupId, nick: Option<String>) -> Result<()> {
        self.join_voice_room(group, FIRST_ROOM, nick).await
    }

    /// Enters one of a group's voice rooms, unless it is full.
    pub async fn join_voice_room(
        &self,
        group: GroupId,
        voice: VoiceRoomId,
        nick: Option<String>,
    ) -> Result<()> {
        let me = self.me();
        let state = self.log(group).await?.state();
        let name = |voice: &VoiceRoomId| {
            state
                .rooms
                .iter()
                .find(|r| r.id == *voice)
                .map(|r| r.name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| {
                    // The first room shows as "General" until someone names it.
                    if *voice == FIRST_ROOM {
                        "General".into()
                    } else {
                        "that voice room".into()
                    }
                })
        };
        match state.barrier(&voice, &me, now_ms()) {
            Some(Barrier::TimedOut(KeptOut {
                until_ms: Some(until),
                ..
            })) => bail!(
                "you can come back to {} in {}",
                name(&voice),
                time_left(until.saturating_sub(now_ms()))
            ),
            Some(_) => bail!("{} is not for you now", name(&voice)),
            None => {}
        }
        let max = state.max_in_room;
        // Someone not heard from for a while (away) keeps no place: a device that crashed
        // would otherwise hold it until it is dropped, two minutes later. Coming back, it is
        // still in the room.
        if let Some(room) = self.inner.node.room(group, voice).await?
            && !room.joined
            && room
                .participants
                .iter()
                .filter(|(d, _, away)| *d != me && !away)
                .count()
                >= usize::from(max)
        {
            bail!("that voice room is full: {max} people at most");
        }
        for other in self.inner.node.groups().await? {
            let other = other.group_id;
            if other != group
                && self
                    .inner
                    .node
                    .rooms(other)
                    .await?
                    .iter()
                    .any(|(_, r)| r.joined)
            {
                self.leave_room(other).await?;
            }
        }
        let nick = match nick {
            Some(nick) => nick,
            None => self
                .profile()
                .await?
                .map(|p| p.name)
                .unwrap_or_else(|| "anon".into()),
        };
        // Another voice room of the group this device is in is left: what it shared there
        // stops being served.
        let other_voice = self
            .inner
            .node
            .rooms(group)
            .await?
            .iter()
            .any(|(v, r)| r.joined && *v != voice);
        // Media from the group's members is taken from now: it may come as soon as it is in.
        self.inner.in_media_room(group, true);
        let node = self.inner.node.clone();
        let joining = async move {
            #[cfg(test)]
            if join_tests::fails(group) {
                // As a switch that left the other room and then failed to join.
                let _ = node.leave_room(group).await;
                return Err(fogata_net::NetError::Stopped);
            }
            node.join_room(group, voice, nick).await
        };
        let joined = match other_voice {
            true => shares::leaving(&self.inner, group, joining).await,
            false => joining.await,
        };
        if joined.is_err() {
            // Media is taken only while this device is in a room of the group, as the node
            // says it is now: a switch can fail after the other room was left. When the node
            // cannot say, it is not taken.
            let in_a_room = match self.inner.node.rooms(group).await {
                Ok(rooms) => rooms.iter().any(|(_, r)| r.joined),
                Err(_) => false,
            };
            self.inner.in_media_room(group, in_a_room);
        }
        Ok(joined?)
    }

    /// Leaves a room on purpose; the files this device shared there stop being served.
    pub async fn leave_room(&self, group: GroupId) -> Result<()> {
        let left = shares::leaving(&self.inner, group, self.inner.node.leave_room(group)).await;
        self.inner.in_media_room(group, false);
        self.inner.lock().left_room.notify_waiters();
        Ok(left?)
    }

    pub async fn say(&self, group: GroupId, text: &str) -> Result<()> {
        anyhow::ensure!(
            text.chars().count() <= fogata_state::MAX_CHAT_CHARS,
            "a message holds at most {} characters",
            fogata_state::MAX_CHAT_CHARS
        );
        Ok(self.inner.node.room_chat(group, text.to_string()).await?)
    }

    /// Tells the others in the voice room of `group` this device is in, those connected
    /// now, that it is typing in the room's chat, or stopped. Nothing is kept.
    pub async fn typing(&self, group: GroupId, typing: bool) -> Result<()> {
        Ok(self.inner.node.typing(group, typing).await?)
    }

    /// A voice room of a group, if a room is open in it.
    pub async fn room(&self, group: GroupId, voice: VoiceRoomId) -> Result<Option<RoomState>> {
        let me = self.me();
        let Some(room) = self.inner.node.room(group, voice).await? else {
            return Ok(None);
        };
        let members = self.log(group).await?.shared_state();
        let book = self.inner.node.friends().await?;
        let state = self.inner.lock();
        let downloads = state.downloads.clone();
        let sent = state.sent.clone();
        drop(state);
        let nicks: HashMap<DevicePublicKey, String> = room
            .participants
            .iter()
            .map(|(d, n, _)| (*d, n.clone()))
            .collect();
        let who = |device: &DevicePublicKey| {
            self.person_with(
                *device,
                nicks.get(device).map(String::as_str),
                book.as_ref(),
                &members,
            )
        };
        let files = room
            .files
            .iter()
            .map(|file| FileView {
                info: file.info.clone(),
                shared_by: who(&file.shared_by),
                shared_ms: file.shared_ms,
                holders: file.holders.iter().map(who).collect(),
                mine: file.holders.contains(&me),
                downloading: downloads.get(&(group, file.info.id)).copied(),
                sent: sent.get(&(group, file.info.id)).copied().unwrap_or(0),
                path: self.inner.shared.get(group, &file.info.id),
            })
            .collect();
        Ok(Some(RoomState {
            started_ms: room.started_ms,
            joined: room.joined,
            participants: room
                .participants
                .iter()
                .map(|(device, _, away)| (who(device), *away))
                .collect(),
            chat: room.chat,
            files,
        }))
    }

    /// Sends a call signal to a connected member of `group`.
    pub async fn signal(
        &self,
        group: GroupId,
        to: DevicePublicKey,
        payload: Vec<u8>,
    ) -> Result<()> {
        Ok(self.inner.node.signal(group, to, payload).await?)
    }

    /// This device's media bridge, started on first use.
    pub async fn media_bridge(&self) -> Result<MediaBridge> {
        let mut bridge = self.inner.bridge.lock().await;
        if let Some((_, info)) = bridge.as_ref() {
            return Ok(info.clone());
        }
        // None starts once the core shuts down: nothing would stop it.
        anyhow::ensure!(
            !self.inner.stopping.load(Ordering::Relaxed),
            "the core is shutting down"
        );
        let secret = |len: usize| -> Result<String> {
            let mut bytes = vec![0u8; len];
            fogata_crypto::random_bytes(&mut bytes)?;
            Ok(hex::encode(bytes))
        };
        let (username, password) = (secret(8)?, secret(16)?);
        let running = fogata_media::bridge::start(
            self.inner.node.clone(),
            fogata_media::bridge::BridgeConfig {
                listen: (bridge_host(), 0).into(),
                username: username.clone(),
                password: password.clone(),
                impairment: None,
                // Test only (debug builds): media over streams even where datagrams would work.
                streams_only: cfg!(debug_assertions)
                    && std::env::var_os("FOGATA_MEDIA_STREAMS").is_some(),
                // Test only (debug builds): no answers to connectivity checks while this
                // file exists.
                unanswered: std::env::var_os("FOGATA_TEST_UNANSWERED")
                    .filter(|_| cfg!(debug_assertions))
                    .map(Into::into),
                // Only the members of the groups whose room this device is in (a call's,
                // too): not those of any group here, nor one taken out of the call's group
                // while its connection stays open.
                calls: Some(fogata_media::bridge::InCall::new({
                    let rooms = self.inner.media_rooms.clone();
                    let node = self.inner.node.background();
                    move |peer| {
                        rooms
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .iter()
                            .any(|group| node.is_member_of(peer, group))
                    }
                })),
            },
        )
        .await?;
        let info = MediaBridge {
            host: running.local_addr().ip(),
            port: running.local_addr().port(),
            username,
            password,
        };
        *bridge = Some((running, info.clone()));
        Ok(info)
    }

    /// Cuts what the connections of the application's call `call` send through the media
    /// bridge (see [`fogata_media::bridge::Bridge::cut_call`]): for a call that ended whose
    /// connection's close hangs in the engine. Nothing to cut without a bridge.
    pub async fn cut_call_media(&self, call: u64) {
        if let Some((running, _)) = self.inner.bridge.lock().await.as_ref() {
            running.cut_call(call);
        }
    }
}

#[cfg(test)]
mod join_tests {
    use std::sync::Mutex;

    use fogata_crypto::GroupId;

    use crate::{Core, NetOptions};

    /// A group whose next join fails, after the node left the room it was in there.
    static FAIL: Mutex<Option<GroupId>> = Mutex::new(None);

    /// Called by [`Core::join_voice_room`] as it joins: whether this join is to fail.
    pub(super) fn fails(group: GroupId) -> bool {
        let mut armed = FAIL.lock().unwrap();
        if *armed == Some(group) {
            *armed = None;
            return true;
        }
        false
    }

    /// A switch to another voice room of the group that fails after the node left the room
    /// it was in leaves this device in no room of the group: media from its members is no
    /// longer taken. A switch that fails while the node is still in the other room keeps it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_switch_of_voice_room_takes_media_only_while_in_a_room() {
        let dir = std::env::temp_dir().join(format!("fogata-failed-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Core::create_profile(&dir, "Ana", None).unwrap();
        let options = NetOptions {
            listen_port: 0,
            use_dht: false,
            use_mdns: false,
            ..Default::default()
        };
        let (core, _events) = Core::start(dir.clone(), options).unwrap();
        let group = core.create_group("crew", 0, &[]).await.unwrap();
        let gaming = core.set_voice_room(group, None, "Gaming").await.unwrap();
        let in_media_room = || core.inner.media_rooms.lock().unwrap().contains(&group);
        let in_a_room = || async {
            core.inner
                .node
                .rooms(group)
                .await
                .unwrap()
                .iter()
                .any(|(_, r)| r.joined)
        };
        core.join_room(group).await.unwrap();
        assert!(in_media_room());

        *FAIL.lock().unwrap() = Some(group);
        assert!(core.join_voice_room(group, gaming, None).await.is_err());
        assert!(!in_a_room().await);
        assert!(
            !in_media_room(),
            "media taken while in no room of the group"
        );

        core.join_room(group).await.unwrap();
        assert!(in_media_room());
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
