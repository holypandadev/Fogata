//! This device's profile and presence sent to members: each one at a time to each member,
//! so an older one never arrives after a newer, and again when one was not taken.

use std::collections::{HashMap, HashSet};

use fogata_proto::MemberRequest;
use libp2p::PeerId;

use super::{Node, Pending};

/// This device's presence, or its profile, on its way to each member ([`Node::send_presence`],
/// [`Node::send_profile_to_member`]).
#[derive(Default)]
pub(super) struct Ways {
    /// Members one is on its way to, one at a time to each: the number it went under, and
    /// whether a newer one waits for it.
    on_its_way: HashMap<PeerId, (u64, bool)>,
    /// Members the last one did not get to, sent it again at the next heartbeat.
    pub(super) lost: HashSet<PeerId>,
    /// The number the next one goes under: the answer to one sent before a member went and
    /// came back is not taken for that of the one on its way now.
    next: u64,
}

/// Most heartbeats between two tries of this device's profile to a member that keeps not
/// taking it: about 160 s.
const PROFILE_WAIT_MOST: u32 = 8;

/// Heartbeats before this device's profile goes again to a member after `failed` tries in a
/// row it did not take: the next one at first, then twice as long each time, up to
/// [`PROFILE_WAIT_MOST`]. A profile carries up to a picture and its animation (more than
/// half a megabyte): a member that refuses it every time is not sent that every heartbeat.
pub(super) fn profile_wait(failed: u32) -> u32 {
    2u32.saturating_pow(failed.saturating_sub(1))
        .min(PROFILE_WAIT_MOST)
}

impl Ways {
    #[cfg(test)]
    pub(super) fn is_on_its_way(&self, peer: &PeerId) -> bool {
        self.on_its_way.contains_key(peer)
    }

    /// As [`Ways::start`], for a status told to a friend (see `Node::send_status`).
    pub(super) fn start_status(&mut self, peer: PeerId) -> Option<u64> {
        self.start(peer)
    }

    /// The status `sent` to the friend on `peer` was answered or lost: whether a newer one
    /// waits, or none if another is on its way by now.
    pub(super) fn end_status(&mut self, peer: &PeerId, sent: u64) -> Option<bool> {
        if !self.is_current(peer, sent) {
            return None;
        }
        self.on_its_way.remove(peer).map(|(_, newer)| newer)
    }

    /// Whether `sent` is the one on its way to `peer` now: the answer to an older one counts
    /// no more.
    fn is_current(&self, peer: &PeerId, sent: u64) -> bool {
        self.on_its_way.get(peer).map(|(n, _)| *n) == Some(sent)
    }

    /// The number one going to `peer` now goes under, or none while another is on its way to
    /// it: that one is followed by a newer once answered.
    fn start(&mut self, peer: PeerId) -> Option<u64> {
        if let Some((_, newer)) = self.on_its_way.get_mut(&peer) {
            *newer = true;
            return None;
        }
        let sent = self.next;
        self.next += 1;
        self.on_its_way.insert(peer, (sent, false));
        self.lost.remove(&peer);
        Some(sent)
    }

    /// The one `sent` to `peer` was answered, `taken` or not, or did not get there, or was
    /// dropped before it went: whether a newer one goes now. One not taken goes again at the
    /// next heartbeat while `peer` is still a `member` (not at once, so that a member refusing
    /// it cannot keep this device sending). One sent before `peer` went counts no more.
    fn done(&mut self, peer: PeerId, sent: u64, taken: bool, member: bool) -> bool {
        if self.on_its_way.get(&peer).map(|(n, _)| *n) != Some(sent) {
            return false;
        }
        let newer = self
            .on_its_way
            .remove(&peer)
            .is_some_and(|(_, newer)| newer);
        if !taken {
            if member {
                self.lost.insert(peer);
            }
            return false;
        }
        newer
    }

    /// `peer`'s last connection closed: one goes anew when it is a member again.
    pub(super) fn gone(&mut self, peer: &PeerId) {
        self.on_its_way.remove(peer);
        self.lost.remove(peer);
    }
}

impl Node {
    /// Sends this device's profile to every member connected now: a changed name or picture
    /// shows on the other devices without waiting for them to reconnect.
    pub(super) fn send_profile_to_members(&mut self) {
        let peers: Vec<PeerId> = self.members.keys().copied().collect();
        for peer in peers {
            self.send_profile_to_member(peer);
        }
    }

    /// Sends member `peer` this device's profile, with its picture's animation. One at a
    /// time, as the presence (see [`Self::send_presence`]): a member keeps whichever comes
    /// last. One not taken goes again at the next heartbeat: it is sent once when a member
    /// connects and once when it changes, and a member that missed it would otherwise show
    /// an older picture, or none, for as long as it stays connected.
    pub(super) fn send_profile_to_member(&mut self, peer: PeerId) {
        let Some(profile) = self.own_profile().map(|p| p.encode()) else {
            return;
        };
        let Some(sent) = self.profile.start(peer) else {
            return;
        };
        let request = MemberRequest::Profile {
            profile,
            animation: self.own_photo_animation().map(serde_bytes::ByteBuf::from),
        };
        self.request(peer, request, Pending::Profile(sent));
    }

    /// The profile `sent` to `peer` was answered, `taken` or not, or was lost (see
    /// [`Ways::done`]). One not taken goes again after [`profile_wait`] heartbeats.
    pub(super) fn profile_done(&mut self, peer: PeerId, sent: u64, taken: bool) {
        let member = self.members.contains_key(&peer);
        let counted = self.profile.is_current(&peer, sent);
        if self.profile.done(peer, sent, taken, member) {
            self.send_profile_to_member(peer);
        }
        if !counted {
            return;
        }
        if taken {
            self.profile_retry.remove(&peer);
        } else if member {
            let retry = self.profile_retry.entry(peer).or_insert((0, 0));
            retry.0 = retry.0.saturating_add(1);
            retry.1 = profile_wait(retry.0);
            tracing::debug!(%peer, "profile not taken, sent again in {} heartbeats", retry.1);
        }
    }

    /// At a heartbeat: this device's profile goes again to the members that did not take it
    /// and whose wait is over.
    pub(super) fn profile_heartbeat(&mut self) {
        let lost: Vec<PeerId> = self.profile.lost.iter().copied().collect();
        for peer in lost {
            if !self.members.contains_key(&peer) {
                self.profile.lost.remove(&peer);
                self.profile_retry.remove(&peer);
                continue;
            }
            let wait = self.profile_retry.get_mut(&peer).map(|r| &mut r.1);
            if let Some(wait) = wait
                && *wait > 1
            {
                *wait -= 1;
                continue;
            }
            self.send_profile_to_member(peer);
        }
    }

    /// Tells every member connected now whether this device appears offline, or is away.
    pub(super) fn send_presence_to_members(&mut self) {
        let peers: Vec<PeerId> = self.members.keys().copied().collect();
        for peer in peers {
            self.send_presence(peer);
        }
    }

    /// Tells member `peer` whether this device appears offline or away. One at a time: two
    /// on their way at once may arrive in either order, and the member would keep the older,
    /// say showing online a device that appears offline. A change meanwhile goes, as it is
    /// then, once the one on its way is answered.
    pub(super) fn send_presence(&mut self, peer: PeerId) {
        let Some(sent) = self.presence.start(peer) else {
            return;
        };
        let request = MemberRequest::Presence {
            hidden: self.hidden,
            away: self.shown_away(),
        };
        self.request(peer, request, Pending::Presence(sent));
    }

    /// The presence `sent` to `peer` was answered, `taken` or not, or was lost (see
    /// [`Ways::done`]).
    pub(super) fn presence_done(&mut self, peer: PeerId, sent: u64, taken: bool) {
        let member = self.members.contains_key(&peer);
        if self.presence.done(peer, sent, taken, member) {
            self.send_presence(peer);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fogata_crypto::DeviceIdentity;
    use fogata_state::GroupLog;
    use libp2p::{
        PeerId,
        request_response::{self, OutboundRequestId},
        swarm::ConnectionId,
    };

    use crate::{
        NodeConfig, NodeEvent, Path,
        group::GroupSetup,
        node::{
            Member, Node, Pending,
            outbox::IN_FLIGHT,
            start,
            tests::{add_member, empty_push, inspect, lone_member},
        },
    };

    /// This device's presence goes to a member one at a time, so that an older one cannot
    /// arrive after a newer and leave the member showing online a device that appears
    /// offline: a change while one is on its way goes once that one is answered. One the
    /// member did not take goes again at the next heartbeat, not at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn presence_goes_to_a_member_one_at_a_time_and_again_when_not_taken() {
        use fogata_proto::MemberResponse;
        let (node, _group) = lone_member();
        let found = inspect(&node, |n| {
            let bea = PeerId::random();
            n.members.insert(
                bea,
                Member {
                    device: DeviceIdentity::generate().unwrap().public_key(),
                    path: Path::Direct,
                    address: "/ip4/198.51.100.7/udp/4001/quic-v1".parse().unwrap(),
                    told: Path::Direct,
                    worse_since: None,
                },
            );
            let on_its_way = |n: &Node| -> Vec<OutboundRequestId> {
                n.pending
                    .iter()
                    .filter(|(_, (p, kind))| *p == bea && matches!(kind, Pending::Presence(_)))
                    .map(|(id, _)| *id)
                    .collect()
            };
            let answer = |n: &mut Node, response: MemberResponse| {
                let id = on_its_way(n)[0];
                let (to, kind) = n.pending.remove(&id).unwrap();
                n.on_response(to, kind, response);
            };
            let mut found = Vec::new();
            n.send_presence(bea);
            n.hidden = true;
            n.send_presence(bea);
            found.push(on_its_way(n).len());
            answer(n, MemberResponse::Ack);
            found.push(on_its_way(n).len());
            answer(n, MemberResponse::Refused);
            found.push(on_its_way(n).len());
            n.member_heartbeat();
            found.push(on_its_way(n).len());
            answer(n, MemberResponse::Ack);
            n.member_heartbeat();
            found.push(on_its_way(n).len());
            found
        })
        .await;
        assert_eq!(found, [1, 1, 0, 1, 0]);
        node.shutdown().await.unwrap();
    }

    /// This device's profile, with its picture's animation, goes to a member one at a time
    /// as its presence does, and again when the member did not take it or it was lost on its
    /// way: at the next heartbeat, then waiting twice as long after each failure in a row. It
    /// goes when the member connects and when it changes, and nothing else sends it, so a
    /// member that missed it would show an older picture, or none, for as long as it stays
    /// connected.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_profile_a_member_did_not_take_goes_again_with_a_growing_wait() {
        use fogata_friends::FriendBook;
        use fogata_proto::MemberResponse;
        let ana = Arc::new(DeviceIdentity::generate().unwrap());
        let log = GroupLog::create(&ana, "g", 1).unwrap();
        let (node, _events) = start(NodeConfig {
            identity: ana.clone(),
            groups: vec![GroupSetup::Member(log)],
            friends: Some(FriendBook::new(&ana, "Ana", 1).unwrap()),
            listen_port: 0,
            bootstrap: Vec::new(),
            use_dht: false,
            use_mdns: false,
            bridge: false,
            peers: Vec::new(),
            remembered: Vec::new(),
            hidden: false,
            spill_dir: None,
        })
        .unwrap();
        let found = inspect(&node, |n| {
            let bea = PeerId::random();
            n.members.insert(
                bea,
                Member {
                    device: DeviceIdentity::generate().unwrap().public_key(),
                    path: Path::Direct,
                    address: "/ip4/198.51.100.7/udp/4001/quic-v1".parse().unwrap(),
                    told: Path::Direct,
                    worse_since: None,
                },
            );
            let on_its_way = |n: &Node| -> Vec<OutboundRequestId> {
                n.pending
                    .iter()
                    .filter(|(_, (p, kind))| *p == bea && matches!(kind, Pending::Profile(_)))
                    .map(|(id, _)| *id)
                    .collect()
            };
            let answer = |n: &mut Node, response: MemberResponse| {
                let Some(&id) = on_its_way(n).first() else {
                    return;
                };
                let (to, kind) = n.pending.remove(&id).unwrap();
                n.on_response(to, kind, response);
            };
            let lose = |n: &mut Node| {
                let Some(&request_id) = on_its_way(n).first() else {
                    return;
                };
                n.on_member_event(request_response::Event::OutboundFailure {
                    peer: bea,
                    connection_id: ConnectionId::new_unchecked(1),
                    request_id,
                    error: request_response::OutboundFailure::Timeout,
                });
            };
            // What is on its way after each heartbeat, `beats` of them.
            let beats = |n: &mut Node, beats: usize| -> Vec<usize> {
                (0..beats)
                    .map(|_| {
                        n.member_heartbeat();
                        on_its_way(n).len()
                    })
                    .collect()
            };
            let mut found = Vec::new();
            n.send_profile_to_members();
            n.send_profile_to_members();
            found.push(vec![on_its_way(n).len()]);
            // Refused: again at the next heartbeat.
            answer(n, MemberResponse::Refused);
            found.push(vec![on_its_way(n).len()]);
            found.push(beats(n, 1));
            // Lost on its way: at the second heartbeat.
            lose(n);
            found.push(beats(n, 2));
            // Refused a third time in a row: at the fourth.
            answer(n, MemberResponse::Refused);
            found.push(beats(n, 4));
            // Taken: nothing more, and the next failure waits one heartbeat again.
            answer(n, MemberResponse::Ack);
            found.push(beats(n, 2));
            n.send_profile_to_members();
            lose(n);
            found.push(beats(n, 1));
            found
        })
        .await;
        assert_eq!(
            found,
            [
                vec![1],
                vec![0],
                vec![1],
                vec![0, 1],
                vec![0, 0, 0, 1],
                vec![0, 0],
                vec![1],
            ]
        );
        node.shutdown().await.unwrap();
    }

    /// This device's presence goes again to a member whose last connection closed once it
    /// is back, whether one was on its way to it then or waiting its turn. The failure of
    /// one that was on its way, which comes after, does not count for the one going now:
    /// two would then be on their way at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn presence_goes_again_to_a_member_that_went_and_came_back() {
        let (node, group) = lone_member();
        let found = inspect(&node, move |n| {
            let (bea, leo) = (PeerId::random(), PeerId::random());
            // Presences on their way to `peer`, and waiting their turn.
            let presences = |n: &Node, peer: PeerId| {
                let on_its_way = n
                    .pending
                    .values()
                    .filter(|(p, kind)| *p == peer && matches!(kind, Pending::Presence(_)))
                    .count();
                let waiting = n.outbox.get(&peer).map_or(0, |o| {
                    o.waiting
                        .iter()
                        .filter(|(_, kind)| matches!(kind, Pending::Presence(_)))
                        .count()
                });
                (on_its_way, waiting)
            };
            let both = |n: &Node| (presences(n, bea), presences(n, leo));
            let mut found = Vec::new();
            add_member(n, group, bea);
            add_member(n, group, leo);
            // To Bea it goes at once, before other requests; to Leo it waits behind them.
            n.send_presence(bea);
            for _ in 1..IN_FLIGHT {
                n.request(bea, empty_push(group), Pending::Push);
            }
            for _ in 0..IN_FLIGHT {
                n.request(leo, empty_push(group), Pending::Push);
            }
            n.send_presence(leo);
            found.push(both(n));
            // Both go, and are back before the failures of what was on its way come.
            n.on_connection_closed(bea, ConnectionId::new_unchecked(1), 0);
            n.on_connection_closed(leo, ConnectionId::new_unchecked(2), 0);
            add_member(n, group, bea);
            add_member(n, group, leo);
            n.hidden = true;
            n.send_presence(bea);
            n.send_presence(leo);
            found.push(both(n));
            let old: Vec<(OutboundRequestId, PeerId)> =
                n.pending.iter().map(|(id, (p, _))| (*id, *p)).collect();
            for (request_id, peer) in old {
                n.on_member_event(request_response::Event::OutboundFailure {
                    peer,
                    connection_id: ConnectionId::new_unchecked(1),
                    request_id,
                    error: request_response::OutboundFailure::ConnectionClosed,
                });
            }
            found.push(both(n));
            // A change now waits for the one on its way.
            n.hidden = false;
            n.send_presence(bea);
            n.send_presence(leo);
            found.push(both(n));
            found
        })
        .await;
        assert_eq!(
            found,
            [
                ((1, 0), (0, 1)),
                // Bea's old one is still counted on its way until its failure comes.
                ((1, 1), (0, 1)),
                ((1, 0), (1, 0)),
                ((1, 0), (1, 0)),
            ]
        );
        node.shutdown().await.unwrap();
    }

    /// A member's profile and picture animation sent again (its answer was lost on the way
    /// back) are taken without telling the application twice; a newer one is told.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_profile_sent_again_is_told_once() {
        use fogata_friends::{Animated, Animation, Avatar, Profile};
        use fogata_proto::{MemberRequest, MemberResponse};
        let ana = Arc::new(DeviceIdentity::generate().unwrap());
        let log = GroupLog::create(&ana, "g", 1).unwrap();
        let (node, mut events) = start(NodeConfig {
            identity: ana,
            groups: vec![GroupSetup::Member(log)],
            friends: None,
            listen_port: 0,
            bootstrap: Vec::new(),
            use_dht: false,
            use_mdns: false,
            bridge: false,
            peers: Vec::new(),
            remembered: Vec::new(),
            hidden: false,
            spill_dir: None,
        })
        .unwrap();
        let bea = Arc::new(DeviceIdentity::generate().unwrap());
        let profile = Profile::sign(
            &bea,
            "Bea",
            Avatar::Photo(b"\x89PNG\r\n\x1a\nstill".to_vec()),
            5,
        )
        .unwrap()
        .encode();
        let animation = Animation::sign(&bea, Animated::Photo, b"still", Vec::new(), 5)
            .unwrap()
            .encode();
        let device = bea.public_key();
        let peer = PeerId::random();
        inspect(&node, move |n| {
            n.members.insert(
                peer,
                Member {
                    device,
                    path: Path::Direct,
                    address: "/ip4/198.51.100.7/udp/4001/quic-v1".parse().unwrap(),
                    told: Path::Direct,
                    worse_since: None,
                },
            );
        })
        .await;
        // Sent, read by the application, sent again, read again: the application is told of
        // it once.
        let mut told = Vec::new();
        for _ in 0..2 {
            let (profile, animation) = (profile.clone(), animation.clone());
            let taken = inspect(&node, move |n| {
                let request = MemberRequest::Profile {
                    profile,
                    animation: Some(serde_bytes::ByteBuf::from(animation)),
                };
                matches!(n.on_request(peer, request), MemberResponse::Ack)
            })
            .await;
            let (mut profiles, mut animations) = (0, 0);
            while let Ok(event) = events.try_recv() {
                match event {
                    NodeEvent::MemberProfile { .. } => profiles += 1,
                    NodeEvent::Animation { .. } => animations += 1,
                    _ => {}
                }
            }
            told.push((taken, profiles, animations));
        }
        assert_eq!(told, [(true, 1, 1), (true, 0, 0)]);
        node.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_member_saying_its_presence_over_and_over_loses_no_other_event() {
        use fogata_proto::MemberRequest;
        let ana = Arc::new(DeviceIdentity::generate().unwrap());
        let log = GroupLog::create(&ana, "g", 1).unwrap();
        let group = log.group_id();
        let (node, mut events) = start(NodeConfig {
            identity: ana,
            groups: vec![GroupSetup::Member(log)],
            friends: None,
            listen_port: 0,
            bootstrap: Vec::new(),
            use_dht: false,
            use_mdns: false,
            bridge: false,
            peers: Vec::new(),
            remembered: Vec::new(),
            hidden: false,
            spill_dir: None,
        })
        .unwrap();
        // While the application is busy (reading nothing), a member says it is away and
        // back again twenty thousand times, a few hundred kilobytes; then the group changes.
        inspect(&node, move |n| {
            let bea = PeerId::random();
            n.members.insert(
                bea,
                Member {
                    device: DeviceIdentity::generate().unwrap().public_key(),
                    path: Path::Direct,
                    address: "/ip4/198.51.100.7/udp/4001/quic-v1".parse().unwrap(),
                    told: Path::Direct,
                    worse_since: None,
                },
            );
            for i in 0..20_000 {
                let away = i % 2 == 0;
                n.on_request(
                    bea,
                    MemberRequest::Presence {
                        hidden: false,
                        away,
                    },
                );
            }
            n.emit(NodeEvent::GroupChanged(group));
        })
        .await;
        let mut changed = false;
        let mut last_presence = None;
        while let Ok(event) = events.try_recv() {
            match event {
                NodeEvent::GroupChanged(g) if g == group => changed = true,
                NodeEvent::MemberPresence { away, .. } => last_presence = Some(away),
                _ => {}
            }
        }
        assert!(changed, "the group change was dropped");
        assert_eq!(
            last_presence,
            Some(false),
            "the last presence said was lost"
        );
        node.shutdown().await.unwrap();
    }
}
