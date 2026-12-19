//! What a change to a group's log brings: members removed let go (and what the relay gave
//! them), keys and rooms brought up to date, the change pushed to the other members, and
//! the group's banner and picture sent to those that keep them.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use fogata_crypto::GroupId;
use fogata_proto::{MemberRequest, SharedBytes};
use fogata_state::{EntryHash, GroupLog};
use libp2p::{
    Multiaddr, PeerId,
    swarm::dial_opts::{DialOpts, PeerCondition},
};

use super::judging::Job;
use super::members::bytes;
use super::{Node, ON_ITS_WAY_AT_MOST, Pending, RecordSent, SEARCH_HARD, now_ms};
use crate::{NodeEvent, Path};

/// How long after a peer the relay no longer serves was disconnected it is dialled again
/// ([`Node::let_go`]).
const REDIAL_LET_GO: Duration = Duration::from_secs(3);
/// How long after a call ends here its people keep what the relay gave them, unless it
/// serves them again by then (another call, a group): enough to go back into the call, not
/// the hour a slot lasts or the day a way through lasts. A call still going on between
/// others through this device then needs another way.
pub(super) const CALL_GRACE: Duration = Duration::from_secs(5 * 60);

/// A banner's or picture record's digest as kept for [`Pending::Banner`] and
/// [`Pending::Picture`], padded with zeros; all zeros for none. A digest is 16 bytes: taken
/// whole rather than as 32 (which made every banner's key the same, so that a banner one
/// member refused was never sent it again, whatever it was).
pub(super) fn banner_key(digest: &[u8]) -> [u8; 32] {
    let mut key = [0; 32];
    let n = digest.len().min(32);
    key[..n].copy_from_slice(&digest[..n]);
    key
}

impl Node {
    /// Disconnects a peer just removed from a group that is neither a member of a group here
    /// nor a friend. One still here as a friend or through a direct chat, and no longer a
    /// member of a group the relay serves, loses what the relay gave it: a slot lasts an hour
    /// and a way through for as long as it is used, and both live on the connections they
    /// came over, so those close if it had either, and it is dialled again a moment later
    /// (once the closed connections are gone at both ends), as the friend it still is, on a
    /// connection that carries neither.
    pub(super) fn let_go(&mut self, peer: PeerId) {
        if !self.members.contains_key(&peer) && !self.is_friend_peer(&peer) {
            let _ = self.swarm.disconnect_peer_id(peer);
            return;
        }
        if crate::locked(&self.relay_peers).contains(&peer) {
            return;
        }
        self.close_relayed_connections(peer);
        if !self.relay_users.remove(&peer) {
            return;
        }
        let addresses: Vec<Multiaddr> = self
            .connections
            .values()
            .filter(|c| c.peer == peer && !matches!(c.path, Path::ThroughMember { .. }))
            .map(|c| c.address.clone())
            .collect();
        tracing::debug!(%peer, "no longer served by the relay: connected anew");
        let _ = self.swarm.disconnect_peer_id(peer);
        if !addresses.is_empty() {
            self.relay_redial
                .insert(peer, (Instant::now() + REDIAL_LET_GO, addresses));
        }
    }

    /// Dials again the peers [`Self::let_go`] disconnected, once it is time, and lets go the
    /// people of a call that ended (see [`CALL_GRACE`]).
    pub(super) fn redial_let_go(&mut self) {
        let now = Instant::now();
        let over: Vec<PeerId> = self
            .after_call
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(peer, _)| *peer)
            .collect();
        for peer in over {
            self.after_call.remove(&peer);
            if !crate::locked(&self.relay_peers).contains(&peer) {
                self.let_go(peer);
            }
        }
        let due: Vec<PeerId> = self
            .relay_redial
            .iter()
            .filter(|(_, (at, _))| *at <= now)
            .map(|(peer, _)| *peer)
            .collect();
        for peer in due {
            let Some((_, addresses)) = self.relay_redial.remove(&peer) else {
                continue;
            };
            self.wanted.want(peer);
            self.dial_opts(
                DialOpts::peer_id(peer)
                    .addresses(addresses)
                    .condition(PeerCondition::Disconnected)
                    .build(),
            );
        }
    }

    /// Forgets that `peer` is a member of `group`; a peer left in no group stops being a
    /// member at all.
    pub(super) fn drop_member(&mut self, group: GroupId, peer: PeerId) {
        let Some(slot) = self.groups.get_mut(&group) else {
            return;
        };
        if !slot.members.remove(&peer) {
            return;
        }
        slot.rosters.remove(&peer);
        slot.roster_refused.remove(&peer);
        slot.roster_heard.remove(&peer);
        slot.banner_peers.remove(&peer);
        slot.banner_refused.remove(&peer);
        slot.picture_peers.remove(&peer);
        slot.picture_refused.remove(&peer);
        // Someone just went, maybe to another network: look for them at every slot for a
        // while, since this side has to learn the new address to punch through to it.
        slot.quiet_lookups = 0;
        slot.searching_until = Some(Instant::now() + SEARCH_HARD);
        slot.last_lookup = None;
        let in_other = self.groups.values().any(|s| s.members.contains(&peer));
        let device = if in_other {
            self.members.get(&peer).map(|m| m.device)
        } else {
            self.members.remove(&peer).map(|m| m.device)
        };
        self.reknow(&peer);
        self.publish_members();
        if let Some(device) = device {
            self.kept_member_gone(group, &device);
            self.emit(NodeEvent::MemberDisconnected {
                group,
                device,
                peer,
            });
        } else {
            self.kept_unknown_member_gone(group);
        }
    }

    /// Spreads new log entries of `group` to its members, drops peers that stopped being
    /// members and reports the change. When this device is no longer a member, the node stops
    /// running the group.
    pub(super) fn after_group_change(
        &mut self,
        group: GroupId,
        mut new: Vec<EntryHash>,
        from: Option<PeerId>,
    ) {
        // Someone left or a rotation was discarded: the member admitted first rotates now.
        // A manager that was not given the current key makes a new one.
        let one_above = self.manager_above_here(group);
        if let Some(slot) = self.groups.get_mut(&group)
            && slot.ctx.moved().is_none()
        {
            new.extend(slot.ctx.rotate_if_leaked(now_ms(), false));
            new.extend(slot.ctx.mend_key(now_ms(), one_above));
        }
        if new.is_empty() {
            return;
        }
        let Some(slot) = self.groups.get(&group) else {
            return;
        };
        // Held once for every member it goes to (see `SharedBytes`).
        let entries: Vec<SharedBytes> = slot
            .ctx
            .encoded(new.iter().copied())
            .into_iter()
            .map(SharedBytes::from)
            .collect();
        let peers: Vec<PeerId> = slot
            .members
            .iter()
            .copied()
            .filter(|p| Some(*p) != from)
            .collect();
        let removed: Vec<PeerId> = slot
            .members
            .iter()
            .filter(|p| {
                self.members
                    .get(p)
                    .is_some_and(|m| !slot.ctx.is_member_device(&m.device))
            })
            .copied()
            .collect();
        // A member that takes this device's leave has it: the group may stop running here.
        let kind = if slot.ctx.my_leave().is_some_and(|l| new.contains(&l)) {
            Pending::Leave(group)
        } else {
            Pending::Push
        };
        for peer in peers.iter().filter(|_| !entries.is_empty()) {
            self.request(
                *peer,
                MemberRequest::Push {
                    group_id: group.as_bytes().to_vec(),
                    entries: entries.clone(),
                },
                kind,
            );
        }
        for peer in removed {
            self.drop_member(group, peer);
            // The log that tells it is on its way to it: disconnecting now would drop it,
            // and the device would go on as a member until it next connected.
            if self.outbox.contains_key(&peer) {
                self.farewell.insert(peer);
            } else {
                self.let_go(peer);
            }
        }
        self.emit(NodeEvent::GroupChanged(group));
        self.rooms_follow_log(group);
        self.forget_settled_joins(group);
        self.group_changed_for_friends(group);
        self.follow_move(group);
        let slot = self.groups.get_mut(&group).expect("checked above");
        if slot.ctx.i_am_member() {
            // Back in (added again): no leave to deliver any more.
            slot.leaving = None;
        } else if slot.ctx.joining().is_none() {
            // Left: the group is gone for the application at once, but runs on here until a
            // member has the leave (when any member is left to have it).
            if let Some(leave) = slot.ctx.my_leave().filter(|_| slot.ctx.member_count() > 0) {
                let told = slot.leaving.replace(leave).is_some();
                let taken = from.is_some() && slot.ctx.signed_on_by_others(&new, &leave);
                let log = slot.ctx.log().clone();
                if !told {
                    self.emit(NodeEvent::Removed { group, log });
                }
                if taken {
                    self.leave_taken(group);
                }
                return;
            }
            let peers: Vec<PeerId> = slot.members.iter().copied().collect();
            for peer in peers {
                self.drop_member(group, peer);
            }
            // Lines of a group this device is no longer in go with it (see kept.rs).
            self.tidy_kept();
            let slot = self.groups.remove(&group).expect("checked above");
            self.publish_members();
            self.provided.1 = None;
            self.emit(NodeEvent::Removed {
                group,
                log: slot.ctx.log().clone(),
            });
        }
    }

    /// A member has this device's leave of `group`: the group, left here already, stops
    /// running.
    pub(super) fn leave_taken(&mut self, group: GroupId) {
        if self.groups.get(&group).is_some_and(|s| s.leaving.is_some()) {
            tracing::debug!("a member has this device's leave");
            self.drop_group(group);
        }
    }

    /// The group's banner changed here: saved like the log, and sent on to the members
    /// that take banners, but not back to `from`.
    pub(super) fn banner_changed(&mut self, group: GroupId, from: Option<PeerId>) {
        let Some(slot) = self.groups.get(&group) else {
            return;
        };
        let peers: Vec<PeerId> = slot
            .banner_peers
            .iter()
            .filter(|p| slot.members.contains(p) && Some(**p) != from)
            .copied()
            .collect();
        self.send_banner_to(group, &peers);
        self.emit(NodeEvent::GroupChanged(group));
    }

    /// The group's picture record changed here: saved like the log, and sent on to the
    /// members that take such records, but not back to `from`.
    pub(super) fn picture_changed(&mut self, group: GroupId, from: Option<PeerId>) {
        let Some(slot) = self.groups.get(&group) else {
            return;
        };
        let peers: Vec<PeerId> = slot
            .picture_peers
            .iter()
            .filter(|p| slot.members.contains(p) && Some(**p) != from)
            .copied()
            .collect();
        self.send_picture_to(group, &peers);
        self.emit(NodeEvent::GroupChanged(group));
    }

    /// At each check of the links: after a banner or picture record was lost to a member
    /// that still keeps them, the record to send goes to it once it is due (see
    /// `RecordSent::due_again`): one dropped before it left once the member's outbox has
    /// none waiting, so that it pushes out no other request, a newer one at once. Each is
    /// charged to the member it goes to, as one its roster asks for is.
    pub(super) fn send_lost_records(&mut self) {
        let groups: Vec<GroupId> = self.groups.keys().copied().collect();
        for group in groups {
            let Some(slot) = self.groups.get(&group) else {
                continue;
            };
            let outbox = &self.outbox;
            let room = |p: &PeerId| outbox.get(p).is_none_or(|o| o.waiting.is_empty());
            let due = |peers: &HashSet<PeerId>, sent: &HashMap<PeerId, RecordSent>, digest| {
                (peers.iter())
                    .filter(|p| slot.members.contains(p))
                    .filter(|p| sent.get(p).is_some_and(|s| s.due_again(&digest, room(p))))
                    .copied()
                    .collect::<Vec<PeerId>>()
            };
            let banners = due(
                &slot.banner_peers,
                &slot.banner_sent,
                banner_key(&slot.ctx.banner_digest()),
            );
            let pictures = due(
                &slot.picture_peers,
                &slot.picture_sent,
                banner_key(&slot.ctx.picture_digest()),
            );
            for peer in banners {
                let bytes = self.send_banner_to(group, &[peer]);
                self.charge_sent_again(peer, bytes);
            }
            for peer in pictures {
                let bytes = self.send_picture_to(group, &[peer]);
                self.charge_sent_again(peer, bytes);
            }
        }
    }

    /// Charges member `peer` for a record of `bytes` sent to it again unasked: after a loss,
    /// or a newer one once the one on its way is answered (see `on_banner_answer`).
    pub(super) fn charge_sent_again(&mut self, peer: PeerId, bytes: usize) {
        if bytes == 0 {
            return;
        }
        if let Some(member) = self.members.get(&peer) {
            (self.limits).charge_served(member.device, bytes, Instant::now());
        }
    }

    /// Sends the group's banner to those of `peers` that may be sent it now: not to one that
    /// refused it, nor to one it went to lately or is on its way to (see [`RecordSent`]).
    /// Returns the bytes sent, to charge the member that asked.
    pub(super) fn send_banner_to(&mut self, group: GroupId, peers: &[PeerId]) -> usize {
        let Some(slot) = self.groups.get_mut(&group) else {
            return 0;
        };
        let digest = banner_key(&slot.ctx.banner_digest());
        let to: Vec<PeerId> = peers
            .iter()
            .filter(|p| {
                RecordSent::may_send(slot.banner_sent.get(p), slot.banner_refused.get(p), &digest)
            })
            .copied()
            .collect();
        let Some(banner) = to.first().and_then(|_| slot.ctx.encoded_banner()) else {
            return 0;
        };
        for peer in &to {
            let before = slot.banner_sent.get(peer);
            slot.banner_sent
                .insert(*peer, RecordSent::now(digest, before));
        }
        for peer in &to {
            self.request(
                *peer,
                MemberRequest::GroupBanner {
                    group_id: group.as_bytes().to_vec(),
                    banner: banner.clone(),
                },
                Pending::Banner(group, digest),
            );
        }
        banner.len() * to.len()
    }

    /// Sends the group's picture record to those of `peers` that may be sent it now, as
    /// [`Self::send_banner_to`] does the banner. Returns the bytes sent.
    pub(super) fn send_picture_to(&mut self, group: GroupId, peers: &[PeerId]) -> usize {
        let Some(slot) = self.groups.get_mut(&group) else {
            return 0;
        };
        let digest = banner_key(&slot.ctx.picture_digest());
        let to: Vec<PeerId> = peers
            .iter()
            .filter(|p| {
                RecordSent::may_send(
                    slot.picture_sent.get(p),
                    slot.picture_refused.get(p),
                    &digest,
                )
            })
            .copied()
            .collect();
        let Some(picture) = to.first().and_then(|_| slot.ctx.encoded_picture()) else {
            return 0;
        };
        for peer in &to {
            let before = slot.picture_sent.get(peer);
            slot.picture_sent
                .insert(*peer, RecordSent::now(digest, before));
        }
        for peer in &to {
            self.request(
                *peer,
                MemberRequest::GroupPicture {
                    group_id: group.as_bytes().to_vec(),
                    picture: picture.clone(),
                },
                Pending::Picture(group, digest),
            );
        }
        picture.len() * to.len()
    }

    /// Asks member `peer` for the entries of `group` it has and this device lacks, unless a
    /// sync with it is on its way already: its answer asks for the next, so a member that
    /// names other heads at every roster gets one at a time. Returns the bytes sent.
    pub(super) fn request_sync(&mut self, peer: PeerId, group: GroupId) -> usize {
        let Some(slot) = self.groups.get_mut(&group) else {
            return 0;
        };
        if slot
            .syncing
            .get(&peer)
            .is_some_and(|at| at.elapsed() < ON_ITS_WAY_AT_MOST)
        {
            return 0;
        }
        slot.syncing.insert(peer, Instant::now());
        let have = bytes(slot.ctx.hashes());
        let sent = have.len() * 32;
        self.request(
            peer,
            MemberRequest::Sync {
                group_id: group.as_bytes().to_vec(),
                have,
            },
            Pending::Sync(group),
        );
        sent
    }

    /// Entries `peer` pushed for `group`: taken as any batch a member sends.
    pub(super) fn take_pushed(&mut self, peer: PeerId, group: GroupId, entries: &[Vec<u8>]) {
        let Some(slot) = self.groups.get_mut(&group) else {
            return;
        };
        let taken = slot.ctx.insert_encoded(entries);
        self.refused_entries(&taken.refused);
        self.after_group_change(group, taken.new, Some(peer));
        if taken.ahead {
            self.group_went_past_this_version(group);
        }
    }

    /// `group` went up to a level of judgment this version does not know (see
    /// [`GroupLog::level_ahead`]): its log here stops there until Fogata is updated. Saved
    /// like any change (the raise itself is not stored: see [`GroupLog::level_ahead`]), so the
    /// person is told now, and after a restart once a member hands the raise on again.
    pub(super) fn group_went_past_this_version(&mut self, group: GroupId) {
        let Some(slot) = self.groups.get(&group) else {
            return;
        };
        tracing::warn!(
            "a manager raised a group to level {}, which this version of Fogata does not know: \
             it waits there until Fogata is updated",
            slot.ctx.log().level_ahead().unwrap_or_default()
        );
        self.emit(NodeEvent::GroupChanged(group));
    }

    /// A removal of this device `peer` showed, judged: `log` is the group's log with it,
    /// taken whole when nothing came meanwhile. Otherwise (this device wrote a new key, a
    /// member synced) its `entries` are judged again on the log as it is now: the peer that
    /// showed them was told they were taken and does not show them again, and the bounded
    /// path would take only a few of them, leaving this device a member for good. Only when
    /// too many jobs wait are they taken as any batch.
    pub(super) fn removal_judged(
        &mut self,
        peer: PeerId,
        group: GroupId,
        entries: Vec<Vec<u8>>,
        log: GroupLog,
    ) {
        let Some(slot) = self.groups.get_mut(&group) else {
            return;
        };
        if let Some(new) = slot.ctx.take_judged(log) {
            self.after_group_change(group, new, Some(peer));
            return;
        }
        // None once this device is no member any more, or holds the removal already.
        let Some(trial) = slot.ctx.removal_trial(&entries) else {
            return;
        };
        if !self.judging.add(peer, group, Job::Removal(trial)) {
            self.take_pushed(peer, group, &entries);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::banner_key;

    /// Two banners have two keys, none has its own: a refusal or a send of one banner says
    /// nothing of another.
    #[test]
    fn each_banner_has_a_key_of_its_own() {
        assert_ne!(banner_key(&[1; 16]), banner_key(&[2; 16]));
        assert_eq!(banner_key(&[]), [0; 32]);
        assert_eq!(banner_key(&[7; 16])[..16], [7; 16]);
    }
}
