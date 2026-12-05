//! Friend requests between members of a group, made from a member's card instead of with a
//! link or a code.
//!
//! The request goes over the member protocol, on a connection where the receiver proved to
//! be the member asked: who it is is known already, so nothing has to be found on the DHT
//! and no secret has to travel apart. It carries what a link's request carries (the
//! requester's profile and request secret, signed and sealed to the receiver), so it becomes
//! an ordinary incoming request there, answered as any other: the acceptance comes back over
//! the friend protocol keyed by the secret the two share, on this connection or, later, by
//! looking each other up under it (see friends.rs).
//!
//! The receiver takes it only from a peer that proved to be a member of a group other than
//! a direct chat's, and only when the profile inside is that member's device. A member's
//! request is shown once in a while at most ([`MEMBER_ASK_EVERY`]), so one that was declined
//! cannot be asked again and again; the requester is not told it was let go, as with a link
//! nobody answers. Older devices cannot read the request, so it goes only to those that
//! advertise [`MEMBER_FRIEND_MARKER`]. What a member advertises comes with identify, on a
//! stream of its own, and a device lists it only to peers it chose or that proved
//! themselves: a member can be connected, and proven, a moment before this device learns
//! it. A request asked for in that moment waits for it ([`MEMBER_ASK_WAIT`] at most) rather
//! than being refused as one to an older copy.

use std::time::{Duration, Instant};

use fogata_crypto::DevicePublicKey;
use fogata_proto::{MEMBER_FRIEND_MARKER, MemberRequest, MemberResponse};
use libp2p::{PeerId, StreamProtocol};

use super::{Node, Pending, now_ms};
use crate::{Command, NodeEvent};

/// See [`MEMBER_FRIEND_MARKER`].
pub(super) const MEMBER_FRIEND_PROTOCOL: StreamProtocol = StreamProtocol::new(MEMBER_FRIEND_MARKER);

/// A member's friend request is shown at most this often: a request that came within it
/// (one declined a moment ago, say) is acknowledged and let go.
pub(super) const MEMBER_ASK_EVERY: Duration = Duration::from_secs(60 * 60);

/// How long a friend request to a member waits for the member's device to say what it
/// takes: more than the moment after which a device tells a peer that just proved itself
/// its protocols again (`PUSH_AGAIN`, shown.rs), as a first telling can be lost.
pub(super) const MEMBER_ASK_WAIT: Duration = Duration::from_secs(12);

impl Node {
    /// Whether `peer` takes [`MemberRequest::FriendAsk`]: `None` until it listed Fogata's
    /// protocols to this device at all, as a member's identify can come after its proof.
    fn takes_member_friend(&self, peer: &PeerId) -> Option<bool> {
        crate::locked(&self.advertised)
            .get(peer)
            .filter(|set| !set.is_empty())
            .map(|set| set.contains(&MEMBER_FRIEND_PROTOCOL))
    }

    fn member_ask_failed(&self, reason: &str) {
        self.emit(NodeEvent::FriendRequestFailed(reason.to_string()));
    }

    /// Sends a friend request to member `device`, listed as `name` until it is answered.
    pub(super) fn ask_member(&mut self, device: DevicePublicKey, name: String, now: u64) {
        self.ask_member_since(device, name, now, Instant::now());
    }

    /// A friend request waiting for what member `peer` takes (see `ask_member_since`) goes
    /// on once it said so.
    pub(super) fn member_identified(&mut self, peer: PeerId) {
        let Some(device) = self.members.get(&peer).map(|m| m.device) else {
            return;
        };
        let Some(waiting) = self
            .friends
            .as_mut()
            .and_then(|f| f.asks_waiting.remove(&device))
        else {
            return;
        };
        self.ask_member_since(device, waiting.0, now_ms(), waiting.1);
    }

    /// Friend requests that waited [`MEMBER_ASK_WAIT`] for what the member takes are sent
    /// now, or told failed.
    pub(super) fn member_asks_overdue(&mut self) {
        let Some(f) = self.friends.as_mut() else {
            return;
        };
        let due: Vec<DevicePublicKey> = f
            .asks_waiting
            .iter()
            .filter(|(_, (_, asked))| asked.elapsed() >= MEMBER_ASK_WAIT)
            .map(|(device, _)| *device)
            .collect();
        for device in due {
            let Some(waiting) = self
                .friends
                .as_mut()
                .and_then(|f| f.asks_waiting.remove(&device))
            else {
                continue;
            };
            self.ask_member_since(device, waiting.0, now_ms(), waiting.1);
        }
    }

    /// [`Node::ask_member`] for a request first asked for at `asked`: while the member's
    /// device has not said yet what it takes, it waits, [`MEMBER_ASK_WAIT`] at most.
    fn ask_member_since(
        &mut self,
        device: DevicePublicKey,
        name: String,
        now: u64,
        asked: Instant,
    ) {
        let Some(f) = self.friends.as_ref() else {
            return;
        };
        if device == f.book.profile.device {
            return self.member_ask_failed("you cannot be friends with yourself");
        }
        if f.book.friends.contains_key(&device) {
            return self.member_ask_failed("you are already friends");
        }
        if f.book.incoming.contains_key(&device) {
            // That member asked first: asking back is saying yes.
            return self.on_friend_command(Command::AnswerFriend {
                device,
                accept: true,
            });
        }
        let peers: Vec<PeerId> = self
            .members
            .iter()
            .filter(|(peer, m)| m.device == device && self.in_regular_group(peer))
            .map(|(peer, _)| *peer)
            .collect();
        if peers.is_empty() {
            return self.member_ask_failed(
                "this member is not connected now; try again when they are online",
            );
        }
        let said: Vec<(PeerId, Option<bool>)> = peers
            .into_iter()
            .map(|p| (p, self.takes_member_friend(&p)))
            .collect();
        let taker = said.iter().find(|(_, takes)| *takes == Some(true));
        let Some(&(peer, _)) = taker else {
            if said.iter().any(|(_, takes)| takes.is_none()) && asked.elapsed() < MEMBER_ASK_WAIT {
                let f = self.friends.as_mut().expect("checked above");
                f.asks_waiting.insert(device, (name, asked));
                return;
            }
            return self.member_ask_failed(
                "this member's copy of Fogata is too old to take friend requests from a group; \
                 send them a friend link instead",
            );
        };
        let local = self.local_peer().to_bytes();
        let f = self.friends.as_mut().expect("checked above");
        let fresh = !f.book.outgoing.contains_key(&device);
        let secret = match f.book.request_sent(device, &name, now) {
            Ok(secret) => secret,
            Err(e) => return self.member_ask_failed(&e.to_string()),
        };
        let sealed = match fogata_friends::member_request(
            &self.identity,
            &f.book.profile,
            &secret,
            &device,
            &local,
            &peer.to_bytes(),
        ) {
            Ok(sealed) => sealed,
            Err(e) => {
                if fresh {
                    f.book.outgoing.remove(&device);
                }
                return self.member_ask_failed(&e.to_string());
            }
        };
        // Announced under the secret the two share from the next slot, and looked up under
        // it: an acceptance made while the two are apart still finds its way.
        f.recent = Some(Instant::now());
        f.last_lookup = None;
        self.provided.1 = None;
        self.changed();
        self.request(
            peer,
            MemberRequest::FriendAsk { sealed },
            Pending::FriendAsk(device, fresh),
        );
    }

    /// The answer to a friend request sent to member `device`: `taken` when it waits there
    /// for the person to answer. One that did not get there is forgotten here, unless an
    /// earlier request to that device (made with a link, say) still waits.
    pub(super) fn member_ask_answered(
        &mut self,
        device: DevicePublicKey,
        fresh: bool,
        taken: bool,
    ) {
        let Some(f) = self.friends.as_mut() else {
            return;
        };
        if taken {
            if let Some(outgoing) = f.book.outgoing.get(&device) {
                let name = outgoing.name.clone();
                self.emit(NodeEvent::FriendRequestSent { device, name });
            }
            return;
        }
        if fresh && f.book.outgoing.remove(&device).is_some() {
            self.changed();
        }
        self.member_ask_failed("the friend request did not reach the member; try again");
    }

    /// A friend request from member `peer`, sealed to this device.
    pub(super) fn on_member_friend_ask(&mut self, peer: PeerId, sealed: &[u8]) -> MemberResponse {
        // Only from a peer that proved to be a member of a group shared with it; a direct
        // chat's group is left out, as its other person may be a former friend.
        let Some(device) = self.members.get(&peer).map(|m| m.device) else {
            return MemberResponse::Refused;
        };
        if !self.in_regular_group(&peer) {
            return MemberResponse::Refused;
        }
        let local = self.local_peer().to_bytes();
        let Some(f) = self.friends.as_mut() else {
            return MemberResponse::Refused;
        };
        let now = Instant::now();
        f.member_asks
            .retain(|_, at| now.duration_since(*at) < MEMBER_ASK_EVERY);
        // Already waiting for an answer here, or shown a moment ago: nothing new to show.
        if f.book.incoming.contains_key(&device) || f.member_asks.contains_key(&device) {
            return MemberResponse::Ack;
        }
        let intro = match fogata_friends::open_member_request(
            &self.identity,
            &local,
            &peer.to_bytes(),
            sealed,
        ) {
            Ok(intro) if intro.profile.device == device => intro,
            Ok(_) => {
                tracing::debug!("{peer} sent a friend request in another device's name");
                return MemberResponse::Refused;
            }
            Err(e) => {
                tracing::debug!("refused a member's friend request from {peer}: {e}");
                return MemberResponse::Refused;
            }
        };
        f.member_asks.insert(device, now);
        self.received_request(peer, intro);
        MemberResponse::Ack
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fogata_crypto::DeviceIdentity;
    use fogata_friends::FriendBook;
    use fogata_proto::MemberResponse;
    use fogata_state::GroupLog;
    use libp2p::PeerId;

    use crate::{
        NodeConfig,
        group::GroupSetup,
        node::{
            Node, start,
            tests::{add_member, inspect},
        },
    };

    /// A request sealed to this device is taken only from the peer that proved to be the
    /// member it names, and a member declined a moment ago is not shown again.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_member_s_own_request_is_taken_and_not_over_and_over() {
        let ana = Arc::new(DeviceIdentity::generate().unwrap());
        let log = GroupLog::create(&ana, "g", 1).unwrap();
        let group = log.group_id();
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
        let outcome = inspect(&node, move |n| {
            let bea = DeviceIdentity::generate().unwrap();
            let book = FriendBook::new(&bea, "Bea", 1).unwrap();
            let (bea_peer, ana_peer) = (PeerId::random(), n.local_peer());
            let sealed = fogata_friends::member_request(
                &bea,
                &book.profile,
                &book.secret,
                &ana.public_key(),
                &bea_peer.to_bytes(),
                &ana_peer.to_bytes(),
            )
            .unwrap();
            let bea_key = bea.public_key();
            let shown = |n: &Node| {
                n.friends
                    .as_ref()
                    .unwrap()
                    .book
                    .incoming
                    .contains_key(&bea_key)
            };
            let taken = |n: &mut Node| {
                matches!(
                    n.on_member_friend_ask(bea_peer, &sealed),
                    MemberResponse::Ack
                )
            };
            // A peer that proved nothing.
            if taken(n) || shown(n) {
                return "taken from a peer that is no member";
            }
            // A member that sends another device's request.
            add_member(n, group, bea_peer);
            if taken(n) || shown(n) {
                return "taken in another member's name";
            }
            // The member that wrote it.
            n.members.get_mut(&bea_peer).unwrap().device = bea_key;
            if !taken(n) || !shown(n) {
                return "the member's own request was not taken";
            }
            // Declined, then asked again at once: acknowledged, not shown.
            let f = n.friends.as_mut().unwrap();
            f.book.answer(&bea_key, false, 2);
            if !taken(n) || shown(n) {
                return "a declined request was shown again at once";
            }
            "ok"
        })
        .await;
        assert_eq!(outcome, "ok");
        node.shutdown().await.unwrap();
    }

    /// A member's device can be connected, and proven, a moment before this device learns
    /// what it takes (identify comes on a stream of its own, and a device lists Fogata's
    /// protocols only to peers it chose or that proved themselves). A friend request asked
    /// for in that moment waits for it, and goes once the member lists the request among
    /// them; a member that lists Fogata's protocols without it is an older copy, told so at
    /// once; one that never says goes on as an older copy after the wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_to_a_member_not_identified_yet_waits_for_what_it_takes() {
        use std::time::{Duration, Instant};

        use libp2p::{StreamProtocol, identify, identity::Keypair, swarm::SwarmEvent};

        use fogata_proto::{MEMBER_FRIEND_MARKER, MEMBER_PROTOCOL};

        use super::MEMBER_ASK_WAIT;
        use crate::{NodeEvent, behaviour::BehaviourEvent};

        let ana = Arc::new(DeviceIdentity::generate().unwrap());
        let log = GroupLog::create(&ana, "g", 1).unwrap();
        let group = log.group_id();
        let (node, mut events) = start(NodeConfig {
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
        // What identify brings of a member that lists `protocols`.
        fn identified(key: &Keypair, protocols: &[&'static str]) -> SwarmEvent<BehaviourEvent> {
            SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Received {
                connection_id: libp2p::swarm::ConnectionId::new_unchecked(7),
                peer_id: key.public().to_peer_id(),
                info: identify::Info {
                    public_key: key.public(),
                    protocol_version: "fogata".into(),
                    agent_version: "fogata".into(),
                    listen_addrs: Vec::new(),
                    protocols: protocols.iter().map(|p| StreamProtocol::new(p)).collect(),
                    observed_addr: "/ip4/127.0.0.1/udp/4001/quic-v1".parse().unwrap(),
                    signed_peer_record: None,
                },
            }))
        }
        // A member of the group, connected and proven, whose identify has not come.
        let member = move |n: &mut Node| {
            let key = Keypair::generate_ed25519();
            let device = DeviceIdentity::generate().unwrap().public_key();
            add_member(n, group, key.public().to_peer_id());
            n.members
                .get_mut(&key.public().to_peer_id())
                .unwrap()
                .device = device;
            (key, device)
        };
        let asked = |n: &Node, device| {
            n.friends
                .as_ref()
                .unwrap()
                .book
                .outgoing
                .contains_key(&device)
        };
        // Every failure the screens were told of so far, but that of a request that went: a
        // made-up member cannot be reached, so one sent to it comes back undelivered.
        async fn failures(events: &mut crate::NodeEvents) -> Vec<String> {
            let mut told = Vec::new();
            while let Ok(Some(event)) =
                tokio::time::timeout(Duration::from_millis(300), events.recv()).await
            {
                if let NodeEvent::FriendRequestFailed(reason) = event
                    && !reason.contains("did not reach")
                {
                    told.push(reason);
                }
            }
            told
        }

        // Asked for before identify: nothing is refused, and it goes once identify lists it.
        let (bea, waited) = inspect(&node, move |n| {
            let (key, device) = member(n);
            n.ask_member(device, "Bea".into(), 2);
            (key, !asked(n, device))
        })
        .await;
        let failed = failures(&mut events).await;
        assert!(
            failed.is_empty(),
            "refused before identify came: {failed:?}"
        );
        assert!(waited, "sent before the member said it takes it");
        let sent = inspect(&node, move |n| {
            let device = n.members[&bea.public().to_peer_id()].device;
            // Identify from before the member was shown them: nothing listed yet.
            n.on_swarm_event_of(identified(&bea, &[]));
            let early = asked(n, device);
            n.on_swarm_event_of(identified(&bea, &[MEMBER_PROTOCOL, MEMBER_FRIEND_MARKER]));
            (early, asked(n, device))
        })
        .await;
        let failed = failures(&mut events).await;
        assert!(failed.is_empty(), "refused: {failed:?}");
        assert_eq!(
            sent,
            (false, true),
            "(sent before listed, sent once listed)"
        );

        // A member listing Fogata's protocols without it: an older copy, told at once.
        inspect(&node, move |n| {
            let (key, device) = member(n);
            n.on_swarm_event_of(identified(&key, &[MEMBER_PROTOCOL]));
            n.ask_member(device, "Cai".into(), 3);
        })
        .await;
        let failed = failures(&mut events).await;
        assert!(
            failed.len() == 1 && failed[0].contains("too old"),
            "an older copy was told {failed:?}"
        );

        // One that never says: after the wait, as an older copy.
        inspect(&node, move |n| {
            let (_key, device) = member(n);
            let long_ago = Instant::now().checked_sub(MEMBER_ASK_WAIT).unwrap();
            n.ask_member_since(device, "Dan".into(), 4, long_ago);
        })
        .await;
        let failed = failures(&mut events).await;
        assert!(
            failed.len() == 1 && failed[0].contains("too old"),
            "a member that never said was told {failed:?}"
        );
        node.shutdown().await.unwrap();
    }
}
