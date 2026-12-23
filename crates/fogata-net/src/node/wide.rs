//! The hole punch that takes many ports, for two devices of which one is behind a NAT that
//! gives it a new port for every destination ("hard"), and the other behind one that keeps
//! its port but lets in only what comes from where the device itself sent ("easy").
//!
//! The scheduled punch cannot work between them: nobody knows the port the hard NAT will
//! give, so the easy one's opening is never where the hard one's packets come from. With no
//! member connected to both, two friends, or two strangers with a link or code, had no way to
//! each other.
//!
//! So the hard side sends from [`SOCKETS`] sockets to the other's one public port, which
//! gives it as many ports of its NAT, each open to that one address; and the easy side sends
//! a small packet from its listening socket to [`KNOCKS`] ports of the hard NAT a slot, none
//! twice. The first that meets one of the open ports gets through (its own NAT is then open
//! to that port), and the hard side dials from the socket it came to: an ordinary QUIC
//! connection, whose handshake proves who answers as in any other dial. Of 64,512 ports with
//! 256 open, 384 tries miss them all in 22% of cases, two slots' in 5%, three in 1%, and four in
//! 0.2%. (Two hard NATs would need some 170,000 tries a side: they still need a member.) That
//! is with one peer to reach at each end; with [`PEERS`] at both, each pair has 128 open and 96
//! tries of a slot, which miss in 83% of cases, and a whole turn's in 39%.
//!
//! The easy side must know the hard one's public address and that its NAT is hard: the hard
//! one puts the address in the names it seals for friends, members and links (see lan.rs),
//! which DHT nodes cannot read. The easy side's address is the one it announces.
//!
//! What this costs is bounded whatever others announce. Each port knocked at, and each
//! socket sent from, is an entry in the table of the home's router, or of the carrier's NAT
//! in front of it, which keeps it 30 s at least and holds a few thousand for everyone there:
//! so a slot's [`KNOCKS`] and the hard side's [`HELD`] ports are shared by the peers tried
//! ([`PEERS`] at most), and not for each (audit 22-Dec, M9: four friends that closed the app
//! took 9,600 entries in the lab), the same peers for a minute, as each other one tried takes
//! ports of its own (audit 23-Dec); and after [`IN_A_ROW`] slots the easy side knocks in every
//! other one only. Past the first [`EAGER`] after a member or friend was found, it is
//! tried one minute in ten, the same one of the wall clock at both ends; found again after it
//! was given up (its announcement outlived its app), it counts as found before for
//! [`EAGER_AGAIN`].

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{StreamExt, stream::FuturesUnordered};
use libp2p::{Multiaddr, PeerId, multiaddr::Protocol, quic::Sockets, swarm::dial_opts::DialOpts};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
};

use super::{Node, candidates::Budget, friends::Target};
use crate::{Path, Tasks, addr};

/// Sockets the hard side sends from, each a port of its NAT.
const SOCKETS: usize = 256;
/// Ports of the hard side's NAT held open at once, whatever peers they are for: those of the
/// minute before, with other peers, close by themselves half a minute or more later.
const HELD: usize = 512;
/// Ports the easy side tries in a slot, for all peers, over [`KNOCKING`].
const KNOCKS: u32 = 384;
const KNOCKING: Duration = Duration::from_secs(8);
/// Packets sent at once, to one peer, and so how often.
const BURST: u32 = 8;
/// Peers tried at once, on either side.
const PEERS: usize = 4;
/// Public addresses of one peer sent to by the hard side.
const ADDRESSES: usize = 2;
/// How often the hard side sends from every socket again: often enough that its NAT keeps the
/// ports (the shortest time a NAT may keep an unanswered one is 30 s, in Linux).
const HOLD: Duration = Duration::from_secs(5);
/// How long after a member or friend was found it is tried in every slot.
const EAGER: Duration = Duration::from_secs(120);
/// How long someone given up and found again is not tried in every slot again.
const EAGER_AGAIN: Duration = Duration::from_secs(60 * 60);
/// Slots in a row, of every so many, in which both ends try later on.
const LATER: u64 = 6;
const LATER_EVERY: u64 = 60;
/// Slots in a row the easy side knocks in for a peer, before it knocks in every other one
/// only: whoever is there is mostly met by then (see above), and what is left is mostly
/// peers that are gone.
const IN_A_ROW: u64 = 4;
/// How long a peer whose packet came through is left to its dial, before another socket of
/// this device's is used for it.
const DIALLING: Duration = Duration::from_secs(10);
/// A connection not heard from for this long may be of a session that ended: QUIC's keep-alives
/// come more often.
const SILENT: Duration = Duration::from_secs(10);
/// The ports a NAT gives: Linux's, and what most take; none below 1024.
const FIRST_PORT: u32 = 1024;
const PORTS: u32 = 65536 - FIRST_PORT;
/// A step through the ports that has no factor in common with [`PORTS`] (2^10 * 3^2 * 7), so
/// that no port comes twice before all have come once.
const STEP: u32 = 25_717;

/// A packet of no QUIC connection: neither a long header, which opens one, nor the id of one
/// the endpoint it gets to has, so that one drops it without an answer.
fn noise() -> [u8; 64] {
    let mut bytes = [0u8; 64];
    let _ = fogata_crypto::random_bytes(&mut bytes);
    bytes[0] &= 0x3f;
    bytes
}

/// The `n`th port tried from `start` on.
fn port(start: u32, n: u32) -> u16 {
    let at = (u64::from(start) + u64::from(n) * u64::from(STEP)) % u64::from(PORTS);
    (FIRST_PORT + at as u32) as u16
}

/// The bursts of a slot that go to the `i`th of `peers` peers: they take turns.
fn bursts(i: usize, peers: usize) -> u32 {
    let all = (KNOCKS / BURST) as usize;
    ((all + peers - 1 - i) / peers) as u32
}

/// The sockets that send to each of `targets` addresses, of [`SOCKETS`].
fn sockets_for(targets: usize) -> usize {
    (HELD / targets.max(1)).min(SOCKETS)
}

/// Which turn of [`LATER`] slots `slot` is in: whom and where this device tries stays the
/// same for a turn, as each change takes as many ports of the router again. One more in each
/// later turn too, which are [`LATER_EVERY`] slots apart: counted by [`LATER`] they would all
/// be multiples of ten, and one of four addresses the same one for ever (audit 23-Dec).
fn turn(slot: u64) -> u64 {
    if slot % LATER_EVERY < LATER {
        slot / LATER_EVERY
    } else {
        slot / LATER
    }
}

/// Where the pair of `a` and `b` stands among others in `slot`, the lowest first: the same
/// at both ends, so that two with many to try mostly try each other in the same slot; and
/// another in each [`turn`], so that each pair gets its own.
fn place(a: &PeerId, b: &PeerId, slot: u64) -> u64 {
    let (a, b) = (a.to_bytes(), b.to_bytes());
    let (low, high) = if a < b { (a, b) } else { (b, a) };
    let hash = blake3::hash(&[&low[..], &high[..], &turn(slot).to_be_bytes()[..]].concat());
    hash.as_bytes()
        .iter()
        .take(8)
        .fold(0, |n, b| n << 8 | u64::from(*b))
}

/// An address the hard side may dial now, from the socket its packet came to, and whose it
/// may be.
pub(super) struct Hit {
    peers: Vec<PeerId>,
    at: SocketAddrV4,
    socket: std::net::UdpSocket,
}

/// The addresses to send to from every socket, and the peers that announce each: the one a
/// friend's device was and the one it is, after it started again, have the same address.
type Targets = Vec<(SocketAddrV4, Vec<PeerId>)>;

/// `peers`, in their order, by where each is: [`PEERS`] of them, those at an address another
/// one gave not counted (one that ended takes no turn of the one that runs there now).
fn by_place<A: PartialEq>(peers: impl Iterator<Item = (PeerId, Vec<A>)>) -> Vec<(A, Vec<PeerId>)> {
    let mut places: Vec<(A, Vec<PeerId>)> = Vec::new();
    let mut taken = 0;
    for (peer, at) in peers {
        let mut new = Vec::new();
        for at in at {
            match places.iter_mut().find(|(known, _)| *known == at) {
                Some((_, there)) => there.push(peer),
                None if taken < PEERS => new.push((at, vec![peer])),
                None => {}
            }
        }
        taken += usize::from(!new.is_empty());
        places.extend(new);
    }
    places
}

pub(super) struct Wide {
    sockets: Sockets,
    tasks: Tasks,
    hits: (mpsc::Sender<Hit>, mpsc::Receiver<Hit>),
    /// The hard side's sockets at work, until there is nobody to reach.
    holding: Option<watch::Sender<Targets>>,
    /// The easy side: the ports tried so far of each NAT (where they start, how many).
    knocked: HashMap<Ipv4Addr, (u32, u32)>,
    /// When each peer tried lately was found first (see [`EAGER_AGAIN`]).
    found: HashMap<PeerId, Instant>,
}

impl Wide {
    pub(super) fn new(sockets: Sockets, tasks: Tasks) -> Self {
        Self {
            sockets,
            tasks,
            hits: mpsc::channel(PEERS),
            holding: None,
            knocked: HashMap::new(),
            found: HashMap::new(),
        }
    }

    pub(super) async fn hit(&mut self) -> Option<Hit> {
        self.hits.1.recv().await
    }

    /// Sends to `targets` from many sockets, those of the slot before if they still run.
    fn hold(&mut self, targets: Targets) {
        if targets.is_empty() {
            // The task ends, and its sockets with it.
            self.holding = None;
            return;
        }
        if let Some(holding) = &self.holding
            && holding.send(targets.clone()).is_ok()
        {
            return;
        }
        tracing::debug!(peers = targets.len(), "punching from many ports");
        let (tell, told) = watch::channel(targets);
        self.holding = Some(tell);
        self.tasks.spawn(hold(told, self.hits.0.clone()));
    }

    /// Tries the next ports of each of `nats` for one slot; of those of `resting`, tried
    /// again later, it stays known which were tried.
    fn knock(&mut self, nats: Vec<Ipv4Addr>, resting: &[Ipv4Addr]) {
        self.knocked
            .retain(|at, _| nats.contains(at) || resting.contains(at));
        if nats.is_empty() {
            return;
        }
        let Some(Ok(socket)) = self.sockets.listening_v4() else {
            return;
        };
        let mut tries = Vec::new();
        let among = nats.len();
        for (i, at) in nats.into_iter().enumerate() {
            let (start, done) = self.knocked.entry(at).or_insert_with(|| {
                let mut bytes = [0u8; 4];
                let _ = fogata_crypto::random_bytes(&mut bytes);
                (u32::from_le_bytes(bytes) % PORTS, 0)
            });
            tracing::debug!(%at, done, "knocking at many ports of a NAT");
            tries.push((at, *start, *done));
            *done = (*done + bursts(i, among) * BURST) % PORTS;
        }
        self.tasks.spawn(async move {
            let mut every = tokio::time::interval(KNOCKING / (KNOCKS / BURST));
            for burst in 0..KNOCKS / BURST {
                every.tick().await;
                let (round, i) = (burst / tries.len() as u32, burst as usize % tries.len());
                let (at, start, done) = tries[i];
                for n in 0..BURST {
                    let to = port(start, done + round * BURST + n);
                    // One not sent (a full buffer) is a try lost.
                    let _ = socket.send_to(&noise(), (at, to));
                }
            }
        });
    }
}

/// Opens [`SOCKETS`] sockets, or as many as the system lets while leaving as many again free.
async fn open() -> Vec<Arc<UdpSocket>> {
    let mut sockets = Vec::with_capacity(SOCKETS);
    while sockets.len() < SOCKETS {
        match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await {
            Ok(socket) => sockets.push(Arc::new(socket)),
            Err(e) => {
                sockets.truncate(sockets.len() / 2);
                tracing::debug!(open = sockets.len(), "fewer ports to punch from: {e}");
                break;
            }
        }
    }
    sockets
}

/// Keeps many ports of this device's NAT open to each of `told`, and gives the socket a
/// packet from one of them comes to; until nobody is told of any more.
async fn hold(mut told: watch::Receiver<Targets>, hits: mpsc::Sender<Hit>) {
    let mut sockets: HashMap<usize, Arc<UdpSocket>> =
        open().await.into_iter().enumerate().collect();
    let heard = |i: usize, socket: Arc<UdpSocket>| async move {
        let mut buffer = [0u8; 64];
        let from = socket.recv_from(&mut buffer).await.map(|(_, from)| from);
        // Windows says here that a packet sent before was refused, and one longer than the
        // buffer fails: neither ends the socket, and neither may turn in a tight loop.
        if from.is_err() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        (i, from.ok())
    };
    let mut hearing: FuturesUnordered<_> = sockets
        .iter()
        .map(|(i, socket)| heard(*i, socket.clone()))
        .collect();
    let mut dialling: HashMap<SocketAddrV4, Instant> = HashMap::new();
    let mut again = tokio::time::interval(HOLD);
    loop {
        tokio::select! {
            changed = told.changed() => match changed {
                Ok(()) => again.reset_immediately(),
                Err(_) => return,
            },
            _ = again.tick() => {
                let targets = told.borrow().clone();
                // The same ones each time, so that no more ports are taken.
                let mut numbers: Vec<usize> = sockets.keys().copied().collect();
                numbers.sort_unstable();
                numbers.retain(|i| *i < sockets_for(targets.len()));
                tracing::debug!(ports = numbers.len(), ?targets, "holding ports open");
                for (sent, i) in numbers.into_iter().enumerate() {
                    let socket = &sockets[&i];
                    for (at, _) in &targets {
                        let _ = socket.try_send_to(&noise(), SocketAddr::V4(*at));
                    }
                    // Not all at once: a home router drops a burst of new ports.
                    if sent % 16 == 15 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            },
            Some((i, from)) = hearing.next() => {
                let target = match from {
                    Some(SocketAddr::V4(from)) => {
                        told.borrow().iter().find(|(at, _)| *at == from).cloned()
                    }
                    _ => None,
                };
                let busy = |at| dialling.get(at).is_some_and(|t: &Instant| t.elapsed() < DIALLING);
                match target {
                    Some((at, peers)) if !busy(&at) => {
                        // Nothing else holds the socket: what heard on it is done.
                        let socket = sockets.remove(&i).and_then(Arc::into_inner);
                        let Some(socket) = socket.and_then(|s| s.into_std().ok()) else {
                            continue;
                        };
                        dialling.insert(at, Instant::now());
                        if hits.send(Hit { peers, at, socket }).await.is_err() {
                            return;
                        }
                    }
                    target => {
                        if let Some((at, _)) = target {
                            tracing::debug!(%at, "another packet through many ports, one being dialled");
                        }
                        if let Some(socket) = sockets.get(&i) {
                            hearing.push(heard(i, socket.clone()));
                        }
                    }
                }
            },
        }
    }
}

/// Whether a member or friend found `ago` is tried in slot `slot` of the wall clock.
fn is_turn(ago: Option<Duration>, slot: u64) -> bool {
    ago.is_some_and(|ago| ago < EAGER) || slot % LATER_EVERY < LATER
}

/// Whether the easy side knocks for it in that slot, one of its turns: in the first
/// [`IN_A_ROW`] of them and then in every other one, so that a router that forgets a
/// connection late (Linux clears those over only now and then) does not gather them. The hard
/// side holds its ports open in all of its turns: they are the same ones.
fn knocks(ago: Option<Duration>, slot: u64) -> bool {
    let row = super::PUNCH_SLOT * IN_A_ROW as u32;
    ago.is_some_and(|ago| ago < row) || slot % LATER_EVERY < IN_A_ROW || slot.is_multiple_of(2)
}

/// The public IPv4 QUIC address in `address`.
fn public_v4(address: &Multiaddr) -> Option<SocketAddrV4> {
    if !addr::is_quic(address) || addr::is_local(address) || addr::is_relayed(address) {
        return None;
    }
    socket_v4(address)
}

/// The IPv4 address and UDP port in `address`.
fn socket_v4(address: &Multiaddr) -> Option<SocketAddrV4> {
    let IpAddr::V4(ip) = addr::ip(address)? else {
        return None;
    };
    let port = address.iter().find_map(|p| match p {
        Protocol::Udp(port) => Some(port),
        _ => None,
    })?;
    Some(SocketAddrV4::new(ip, port))
}

impl Node {
    /// The peers of `may` to try in this slot, those someone waits for first, then as
    /// [`place`] says; each with whether the easy side knocks for it in this one.
    fn wide_peers(
        &mut self,
        slot: u64,
        may: impl Fn(&Self, &PeerId) -> bool,
    ) -> Vec<(PeerId, bool)> {
        let mut found = std::mem::take(&mut self.wide.found);
        found.retain(|_, at| at.elapsed() < EAGER_AGAIN);
        let me = self.local_peer();
        let mut peers: Vec<(bool, u64, PeerId, bool)> = Vec::new();
        for peer in self.candidates.keys() {
            if self.swarm.is_connected(peer) && !self.only_relayed(peer) {
                found.remove(peer);
                continue;
            }
            if !may(self, peer) {
                continue;
            }
            let last = self.candidate_found.get(peer);
            // A link, a code and a move last minutes: tried for as long.
            let hurried = matches!(last, Some((Budget::Move, _)))
                || self.friends.as_ref().is_some_and(|f| {
                    matches!(
                        f.targets.get(peer),
                        Some(Target::LinkOwner | Target::CodeOwner | Target::Requester)
                    )
                });
            let ago = last.map(|(_, at)| found.entry(*peer).or_insert(*at).elapsed());
            if hurried || is_turn(ago, slot) {
                let now = hurried || knocks(ago, slot);
                peers.push((!hurried, place(&me, peer, slot), *peer, now));
            }
        }
        self.wide.found = found;
        peers.sort_unstable();
        (peers.into_iter())
            .map(|(.., peer, now)| (peer, now))
            .collect()
    }

    /// Tries, for this slot, the peers only a punch of many ports may reach.
    pub(super) fn wide_slot(&mut self, slot: u64) {
        let own_ips = self.own_public_ips();
        if self.hard_nat.is_some() {
            self.wide.knock(Vec::new(), &[]);
            let own = self.own_networks();
            let at = |n: &Self, peer: &PeerId| -> Vec<SocketAddrV4> {
                if n.lan_keys.hard_nat(peer).is_some() {
                    return Vec::new();
                }
                let mut at: Vec<SocketAddrV4> = (n.candidates[peer].iter())
                    .filter(|a| own.may_dial(a, addr::Reach::OwnNetwork))
                    .filter_map(public_v4)
                    .filter(|at| !own_ips.contains(&IpAddr::V4(*at.ip())))
                    .filter(|at| !n.reached_at(*at))
                    .collect();
                at.sort_unstable();
                at.dedup();
                if at.len() > ADDRESSES {
                    let first = turn(slot) as usize * ADDRESSES % at.len();
                    at.rotate_left(first);
                    at.truncate(ADDRESSES);
                }
                at
            };
            let peers = self.wide_peers(slot, |n, peer| !at(n, peer).is_empty());
            let targets = by_place(peers.iter().map(|(peer, _)| (*peer, at(self, peer))));
            self.wide.hold(targets);
            return;
        }
        self.wide.hold(Vec::new());
        // Only from a port this device knows its NAT keeps, the one it announces.
        if !self.has_public(true) {
            self.wide.knock(Vec::new(), &[]);
            return;
        }
        let at = |n: &Self, peer: &PeerId| {
            (n.lan_keys.hard_nat(peer)).filter(|at| !own_ips.contains(&IpAddr::V4(*at)))
        };
        let peers = self.wide_peers(slot, |n, peer| at(n, peer).is_some());
        let resting: Vec<Ipv4Addr> = (peers.iter())
            .filter(|(_, now)| !now)
            .filter_map(|(peer, _)| at(self, peer))
            .collect();
        let now = peers.iter().filter(|(_, now)| *now);
        let nats = by_place(now.map(|(p, _)| (*p, at(self, p).into_iter().collect())));
        let nats = nats.into_iter().map(|(at, _)| at).collect();
        self.wide.knock(nats, &resting);
    }

    /// Whether a direct QUIC connection from `at` is open and heard from lately. A friend's
    /// device that started again has the address its session that ended had: once the new one
    /// is connected, what is still announced of the old one leads nowhere else. A connection
    /// gone silent does not count: it may be the one that ended.
    fn reached_at(&self, at: SocketAddrV4) -> bool {
        self.connections.values().any(|c| {
            !matches!(c.path, Path::ThroughMember { .. })
                && addr::is_quic(&c.address)
                && socket_v4(&c.address) == Some(at)
                && crate::datagram::silent_for(&c.peer).is_some_and(|d| d < SILENT)
        })
    }

    /// A peer's packet came to one of the many sockets: it is dialled from it.
    pub(super) fn on_wide_hit(&mut self, hit: Hit) {
        let Hit {
            mut peers,
            at,
            socket,
        } = hit;
        peers.retain(|peer| !self.swarm.is_connected(peer) || self.only_relayed(peer));
        // The dial goes to whoever answers there: with one of them connected, it would open
        // another connection to it, slot after slot (audit 23-Dec, M3).
        if peers.is_empty() || self.reached_at(at) {
            tracing::debug!(%at, "a packet of someone reached already got through many ports");
            return;
        }
        tracing::info!(
            ?peers,
            "a hole punch through many ports got through; dialling"
        );
        let address = Multiaddr::empty()
            .with(Protocol::Ip4(*at.ip()))
            .with(Protocol::Udp(at.port()))
            .with(Protocol::QuicV1);
        self.wide.sockets.give(SocketAddr::V4(at), socket);
        for peer in &peers {
            self.wanted.want(*peer);
            self.punching.insert(*peer, Instant::now());
        }
        // Beside the slot's own dial, which goes from a port the other end does not expect.
        // Whoever answers there is the one that runs now, and its handshake says who: a dial
        // to one that ended would fail, and the socket whose packet got through with it. So
        // even with one known there: a friend that started again a moment ago is punched
        // back before its new session is found here.
        let opts = DialOpts::unknown_peer_id()
            .address(address)
            .allocate_new_port()
            .build();
        self.punch_dials.insert(opts.connection_id());
        if let Err(e) = self.swarm.dial(opts) {
            tracing::debug!(%at, "the dial did not start: {e}");
            self.wide.sockets.take(&SocketAddr::V4(at));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// No port is tried twice before each was once, wherever it starts, and none is below
    /// those a NAT gives.
    #[test]
    fn every_port_is_tried_once() {
        for start in [0, 1, 40_000, PORTS - 1] {
            let tried: HashSet<u16> = (0..PORTS).map(|n| port(start, n)).collect();
            assert_eq!(tried.len(), PORTS as usize);
            assert!(tried.iter().all(|p| u32::from(*p) >= FIRST_PORT));
        }
    }

    #[test]
    fn no_noise_is_taken_for_a_quic_packet() {
        assert!((0..200).all(|_| noise()[0] & 0xc0 == 0));
    }

    /// Someone found long ago is tried in the same slots at both ends, one minute in ten.
    #[test]
    fn those_found_long_ago_are_tried_one_minute_in_ten() {
        let long = Some(Duration::from_secs(3600));
        assert!((0..60).all(|slot| is_turn(Some(Duration::from_secs(5)), slot)));
        for ago in [long, None] {
            assert_eq!((600..660).filter(|slot| is_turn(ago, *slot)).count(), 6);
        }
    }

    /// The easy side knocks in four slots in a row, then in every other one.
    #[test]
    fn the_easy_side_knocks_less_after_a_while() {
        let turns = |found: u64| -> Vec<u64> {
            (0..12)
                .filter(|i| {
                    let ago = Some(Duration::from_secs(i * 10));
                    is_turn(ago, found + i) && knocks(ago, found + i)
                })
                .collect()
        };
        assert_eq!(turns(610), [0, 1, 2, 3, 4, 6, 8, 10]);
        assert_eq!(turns(611), [0, 1, 2, 3, 5, 7, 9, 11]);
        let long = Some(Duration::from_secs(3600));
        let later: Vec<u64> = (600..660)
            .filter(|slot| is_turn(long, *slot) && knocks(long, *slot))
            .collect();
        assert_eq!(later, [600, 601, 602, 603, 604]);
    }

    /// What a slot takes of a router's table is the same for one peer or four: the knocks go
    /// round them, none twice, and the hard side's ports are shared (audit 22-Dec, M9).
    #[test]
    fn the_ports_of_a_slot_are_shared_by_its_peers() {
        for peers in 1..=PEERS {
            let mut next = vec![0; peers];
            for burst in 0..KNOCKS / BURST {
                let i = burst as usize % peers;
                assert_eq!(burst / peers as u32, next[i]);
                next[i] += 1;
            }
            assert!((0..peers).all(|i| next[i] == bursts(i, peers)));
            assert_eq!(next.iter().sum::<u32>() * BURST, KNOCKS);
        }
        assert_eq!(sockets_for(1), SOCKETS);
        for targets in 1..=PEERS * ADDRESSES {
            assert!(sockets_for(targets) >= 64 && sockets_for(targets) * targets <= HELD);
        }
    }

    /// A device started again has the address it had, and those it was before may be found
    /// still: they are one place to try, not one each, and take nobody else's turn.
    #[test]
    fn those_at_one_address_are_one_place() {
        let peer: Vec<PeerId> = (0..8).map(|_| PeerId::random()).collect();
        let at = |i: usize, at: &[u32]| (peer[i], at.to_vec());
        let places = by_place([at(0, &[1]), at(1, &[1]), at(2, &[1]), at(3, &[1])].into_iter());
        assert_eq!(places, vec![(1, peer[..4].to_vec())]);
        // Four places, whoever comes after them; one more there is not left out.
        let all = [
            at(0, &[1]),
            at(1, &[1, 2]),
            at(2, &[3]),
            at(3, &[4, 5]),
            at(4, &[6]),
            at(5, &[7, 3]),
        ];
        let places = by_place(all.into_iter());
        let addresses: Vec<u32> = places.iter().map(|(at, _)| *at).collect();
        assert_eq!(addresses, [1, 2, 3, 4, 5]);
        assert_eq!(places[2].1, [peer[2], peer[5]]);
    }

    /// Whom and where a slot tries stays the same for a turn, and every one of a peer's
    /// addresses has its own in the later turns too, an hour's tenths apart (audit 23-Dec).
    #[test]
    fn a_turn_lasts_and_each_address_gets_one() {
        let (a, b) = (PeerId::random(), PeerId::random());
        for first in [0, 6, 54, 60, 6_000] {
            let places: HashSet<u64> = (first..first + LATER).map(|s| place(&a, &b, s)).collect();
            assert_eq!(places.len(), 1);
        }
        for len in 3..=12 {
            let (mut later, mut soon) = (HashSet::new(), HashSet::new());
            for slot in 60_000..66_000 {
                let first = turn(slot) as usize * ADDRESSES % len;
                for i in 0..ADDRESSES {
                    soon.insert((first + i) % len);
                    if is_turn(None, slot) {
                        later.insert((first + i) % len);
                    }
                }
            }
            assert_eq!((later.len(), soon.len()), (len, len));
        }
    }

    /// With many to try, each has its turn, whatever their number (with 60 of them, a turn
    /// told by the slot alone left 51 out for good), and the two of a pair mostly have it in
    /// the same slot (audit 22-Dec).
    #[test]
    fn each_of_many_gets_its_turn_and_both_ends_the_same() {
        let me = PeerId::random();
        let others: Vec<PeerId> = (0..60).map(|_| PeerId::random()).collect();
        let first = |me: &PeerId, others: &[PeerId], slot| -> Vec<PeerId> {
            let mut by: Vec<_> = others.iter().map(|p| (place(me, p, slot), *p)).collect();
            by.sort_unstable();
            by.into_iter().take(PEERS).map(|(_, p)| p).collect()
        };
        let later = (0..60_000).filter(|slot| is_turn(None, *slot));
        let (mut tried, mut both, mut turns) = (HashSet::new(), 0, 0);
        for slot in later {
            for peer in first(&me, &others, slot) {
                tried.insert(peer);
                turns += 1;
                // That one's own list, as long and with nobody else in common.
                let mut theirs: Vec<PeerId> = (0..59).map(|_| PeerId::random()).collect();
                theirs.push(me);
                both += usize::from(first(&peer, &theirs, slot).contains(&me));
            }
            if turns >= 12_000 {
                break;
            }
        }
        assert_eq!(tried.len(), others.len());
        assert!(both * 2 > turns, "{both} of {turns} at both ends");
    }

    /// Someone given up and found again is not tried in every slot anew (audit 22-Dec): its
    /// old announcement may be all there is. One that was connected is.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_found_again_is_not_tried_in_every_slot_anew() {
        let (node, group) = crate::node::tests::lone_member();
        // Not a slot of those both ends try later on.
        let slot = 30;
        let tried = crate::node::tests::inspect(&node, move |n| {
            let peer = PeerId::random();
            let find = |n: &mut Node, ago| {
                let at = Instant::now().checked_sub(ago).unwrap();
                n.candidates.entry(peer).or_default();
                n.candidate_found.insert(peer, (Budget::Group(group), at));
                n.wide_peers(slot, |_, _| true).len()
            };
            let first = find(n, Duration::ZERO);
            // As found three minutes ago, then given up and found now.
            n.wide.found.clear();
            let later = find(n, EAGER + Duration::from_secs(60));
            n.forget_candidate(peer);
            let again = find(n, Duration::ZERO);
            (first, later, again)
        })
        .await;
        assert_eq!(tried, (1, 0, 0));
        node.shutdown().await.unwrap();
    }

    /// A friend that started again answers a punch meant for its session that ended, the only
    /// one known here yet: it is connected all the same (one run in a hundred of the lab's
    /// friends-link-symmetric-cone failed so).
    #[tokio::test(flavor = "multi_thread")]
    async fn whoever_answers_a_punch_is_connected() {
        use crate::node::tests::{inspect, lone_member};
        let ((here, _), (there, _)) = (lone_member(), lone_member());
        let (now, port) = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let at = inspect(&there, |n| {
                    let port = n.listen_addrs.iter().find_map(|a| {
                        let quic = a.iter().any(|p| p == Protocol::QuicV1);
                        a.iter().find_map(|p| match p {
                            Protocol::Udp(port) if quic => Some(port),
                            _ => None,
                        })
                    });
                    port.map(|port| (n.local_peer(), port))
                })
                .await;
                match at {
                    Some(at) => break at,
                    None => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await
        .expect("it does not listen");
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        inspect(&here, move |n| {
            n.on_wide_hit(Hit {
                peers: vec![PeerId::random()],
                at: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
                socket,
            });
        })
        .await;
        tokio::time::timeout(Duration::from_secs(20), async {
            while !inspect(&here, move |n| n.swarm.is_connected(&now)).await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the one that answered was not connected");
        // What still comes from there, meant for the session that ended, opens no other
        // connection to the one that runs (audit 23-Dec, M3); nor is it sent to any more.
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let (reached, dials) = inspect(&here, move |n| {
            let before = n.punch_dials.len();
            n.on_wide_hit(Hit {
                peers: vec![PeerId::random()],
                at,
                socket,
            });
            (n.reached_at(at), n.punch_dials.len() - before)
        })
        .await;
        assert_eq!((reached, dials), (true, 0));
        here.shutdown().await.unwrap();
        there.shutdown().await.unwrap();
    }

    #[test]
    fn only_a_public_quic_address_is_sent_to() {
        let at = |s: &str| public_v4(&s.parse().unwrap());
        assert_eq!(
            at("/ip4/203.0.113.5/udp/4001/quic-v1"),
            Some("203.0.113.5:4001".parse().unwrap())
        );
        for no in [
            "/ip4/192.168.1.5/udp/4001/quic-v1",
            "/ip4/203.0.113.5/tcp/4001",
            "/ip6/2001:db8::1/udp/4001/quic-v1",
        ] {
            assert_eq!(at(no), None, "{no}");
        }
    }

    /// The hard side's part whole, on this computer: a packet from the peer to one of its
    /// ports gives that socket, still bound there, once; one from anyone else gives nothing;
    /// and with nobody to reach the sockets go.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_packet_from_the_peer_gives_the_socket_it_came_to() {
        let peer = PeerId::random();
        let easy = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(at) = easy.local_addr().unwrap() else {
            panic!("an IPv4 address");
        };
        let tasks = Tasks::new();
        let mut wide = Wide::new(Sockets::default(), tasks.clone());
        wide.hold(vec![(at, vec![peer])]);
        let mut ports = HashSet::new();
        let mut buffer = [0u8; 64];
        while ports.len() < 32 {
            let heard = tokio::time::timeout(Duration::from_secs(20), easy.recv_from(&mut buffer));
            let (_, from) = heard.await.expect("no more ports").unwrap();
            ports.insert(from);
        }
        let mut ports = ports.into_iter();
        let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        stranger.send_to(b"x", ports.next().unwrap()).await.unwrap();
        let none = tokio::time::timeout(Duration::from_millis(500), wide.hit()).await;
        assert!(
            none.is_err(),
            "a stranger's packet was taken for the peer's"
        );
        let open = ports.next().unwrap();
        easy.send_to(b"x", open).await.unwrap();
        let hit = tokio::time::timeout(Duration::from_secs(20), wide.hit())
            .await
            .expect("the peer's packet gave nothing")
            .unwrap();
        assert_eq!((hit.peers, hit.at), (vec![peer], at));
        assert_eq!(hit.socket.local_addr().unwrap().port(), open.port());
        // Another right after: the first is being dialled.
        easy.send_to(b"x", ports.next().unwrap()).await.unwrap();
        let none = tokio::time::timeout(Duration::from_millis(500), wide.hit()).await;
        assert!(none.is_err(), "a second socket for a peer being dialled");
        wide.hold(Vec::new());
        tokio::time::timeout(Duration::from_secs(20), async {
            while tasks.running() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the sockets stayed open with nobody to reach");
    }
}
