//! Addresses the person gave (`NodeConfig::peers`), dialled again until they are reached.
//! The dial at start was the only one: when it failed (the device there was not up yet,
//! the way was not open, or its first packets were lost), nothing else might ever bring
//! that peer, as with no discovery a member or friend that never heard of this device does
//! not dial it, and a new run of this device is a new peer to everyone. So an address given
//! that was not reached yet is dialled again after [`GIVEN_FIRST_WAIT`], then after twice as
//! long each time, up to [`GIVEN_MAX_WAIT`], and from the first wait again after a network
//! change. Once a member or friend is reached there it is left to what brings back those lost
//! (`redial_lost`, the remembered addresses). A connection alone is not that: this end of a
//! handshake may take it as made while the other gave up on it (its last packets lost), and
//! something else may answer there first. While such a connection lasts the address is not
//! dialled; once it is gone, it is again (item 53: a device started again over a way that lost
//! packets connected so once, forgot the address, and never got to its member).

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use libp2p::{Multiaddr, PeerId, multiaddr::Protocol};

use super::{Node, PUNCH_ATTEMPT};
use crate::addr;

/// Wait before an address given is dialled again: longer than a dial takes to give up
/// (`PUNCH_ATTEMPT`), so that two dials there never run at once.
const GIVEN_FIRST_WAIT: Duration = Duration::from_secs(10);
const _: () = assert!(PUNCH_ATTEMPT.as_millis() < GIVEN_FIRST_WAIT.as_millis());
/// Longest wait between dials of an address given that keeps failing.
const GIVEN_MAX_WAIT: Duration = Duration::from_secs(120);

/// An address given where no member or friend was reached yet, and when it is looked at next.
#[derive(Debug)]
pub(super) struct GivenAddress {
    address: Multiaddr,
    /// Dials there since the first wait.
    failed: u32,
    next: Instant,
}

impl GivenAddress {
    pub(super) fn new(address: Multiaddr, now: Instant) -> Self {
        Self {
            address,
            failed: 0,
            next: now + GIVEN_FIRST_WAIT,
        }
    }
}

/// The wait after `failed` dials that did not connect.
fn wait_after(failed: u32) -> Duration {
    GIVEN_FIRST_WAIT
        .saturating_mul(2u32.saturating_pow(failed.saturating_sub(1)))
        .min(GIVEN_MAX_WAIT)
}

impl Node {
    /// Dials the addresses given that are due, and forgets those where a member or friend was
    /// reached: one connected at that address, or the peer it names.
    pub(super) fn redial_given(&mut self) {
        if self.stopping.is_some() || self.given.is_empty() {
            return;
        }
        let now = Instant::now();
        // Where this device is connected, and whether to a member or friend.
        let mut at: HashMap<Multiaddr, bool> = HashMap::new();
        let mut to: HashMap<PeerId, bool> = HashMap::new();
        for c in self.connections.values() {
            let proven = self.members.contains_key(&c.peer) || self.is_friend_peer(&c.peer);
            *at.entry(addr::without_peer(&c.address)).or_default() |= proven;
            *to.entry(c.peer).or_default() |= proven;
        }
        let reached = |given: &GivenAddress| {
            let named = given.address.iter().find_map(|p| match p {
                Protocol::P2p(peer) => to.get(&peer),
                _ => None,
            });
            let there = at.get(&addr::without_peer(&given.address));
            match (there, named) {
                (None, None) => None,
                (there, named) => Some(there == Some(&true) || named == Some(&true)),
            }
        };
        self.given.retain(|given| reached(given) != Some(true));
        let mut due = Vec::new();
        for given in (self.given.iter_mut()).filter(|g| g.next <= now && reached(g).is_none()) {
            given.failed = given.failed.saturating_add(1);
            given.next = now + wait_after(given.failed);
            due.push(given.address.clone());
        }
        if !due.is_empty() {
            tracing::debug!("dialling again addresses given not reached yet: {due:?}");
            // The person gave them, as at start: vouched for again before each dial, as a
            // vouch lasts a minute (see `addr::vouch_for`).
            addr::vouch_for(None, &due);
            self.dial_addresses(due);
        }
    }

    /// The network changed: addresses given are dialled again at the next look, from the
    /// first wait.
    pub(super) fn given_afresh(&mut self) {
        let now = Instant::now();
        for given in &mut self.given {
            given.failed = 0;
            given.next = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_doubles_up_to_the_most() {
        let waits: Vec<u64> = (1..=7).map(|n| wait_after(n).as_secs()).collect();
        assert_eq!(waits, [10, 20, 40, 80, 120, 120, 120]);
        assert_eq!(wait_after(u32::MAX), GIVEN_MAX_WAIT);
    }
}
