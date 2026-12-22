//! A group continued without someone: when nobody that manages it is left (its only manager
//! lost their device, or its log is full and nobody may move it), any member makes a new
//! group with the others ([`fogata_state::GroupLog::new_log_to_continue`]), and each of them
//! says whether to join it.
//!
//! Members need not be friends, so the new group goes to them over the group they share:
//! every device that runs both sends it to the members of both that it meets in the old one
//! and not in the new ([`MemberRequest::Continued`]). There it is judged and shown as a
//! group a friend offers is (see friend_offers.rs), under the same bounds, and a `Leave`
//! that declines it comes back the same way. Nothing is written in the old group, which
//! goes on for who stays.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use fogata_crypto::{DevicePublicKey, GroupId};
use fogata_proto::{CONTINUE_MARKER, FriendResponse, MemberRequest, MemberResponse};
use fogata_state::Entry;
use libp2p::{PeerId, StreamProtocol};
use serde_bytes::ByteBuf;

use super::{
    Node, Pending,
    friend_offers::{OfferPart, Offering, OffersIn},
    members::group_of,
};

/// See [`CONTINUE_MARKER`].
pub(super) const CONTINUE_PROTOCOL: StreamProtocol = StreamProtocol::new(CONTINUE_MARKER);

/// How long after a new group was sent to a member it is sent again because it changed: each
/// time its whole log goes, to everyone who has not answered yet (audit 22-Dec).
const AGAIN: Duration = Duration::from_secs(10 * 60);

/// The groups here that go on from others, and what of them is on its way.
#[derive(Default)]
pub(super) struct Continued {
    /// For each new group, the one it goes on from.
    from: HashMap<GroupId, GroupId>,
    /// Peers sent a new group on this connection, or being sent it: when, and whether it
    /// changed since.
    sent: HashMap<(PeerId, GroupId), (Instant, bool)>,
    sending: HashMap<(PeerId, GroupId), Offering>,
    /// Parts of new groups that members are sending.
    offers_in: OffersIn,
}

impl Continued {
    /// `group` changed (a member added again, say): it is offered again to who is not in it,
    /// [`AGAIN`] after it was last.
    pub(super) fn changed(&mut self, group: GroupId) {
        for ((_, to), (_, changed)) in &mut self.sent {
            *changed |= *to == group;
        }
    }

    /// Whether the new group `to` goes to `peer`: not sent on this connection, or changed
    /// since, a while ago.
    fn is_due(&self, peer: PeerId, to: GroupId) -> bool {
        (self.sent.get(&(peer, to))).is_none_or(|(at, changed)| *changed && at.elapsed() >= AGAIN)
    }
}

impl Node {
    /// See [`crate::NodeHandle::continues`].
    pub(super) fn continues(&mut self, from: GroupId, to: GroupId) {
        if from != to {
            self.continued.from.insert(to, from);
            self.offer_continued();
        }
    }

    /// Whether `peer` said it takes [`MemberRequest::Continued`].
    fn takes_continued(&self, peer: &PeerId) -> bool {
        (crate::locked(&self.advertised).get(peer))
            .is_some_and(|listed| listed.contains(&CONTINUE_PROTOCOL))
    }

    /// Sends each group that goes on from another to the members of both met in the old one
    /// that do not run the new one. At each heartbeat, and when a group changes.
    pub(super) fn offer_continued(&mut self) {
        self.continued.offers_in.forget_stale(Instant::now());
        if self.continued.from.is_empty() {
            return;
        }
        // Forgotten once the member is gone, so it is sent again when it is back.
        let (from, groups) = (&self.continued.from, &self.groups);
        let here = |peer: &PeerId, to: &GroupId| {
            (from.get(to).and_then(|f| groups.get(f))).is_some_and(|s| s.members.contains(peer))
        };
        self.continued.sent.retain(|(p, to), _| here(p, to));
        self.continued.sending.retain(|(p, to), _| here(p, to));
        let mut due = Vec::new();
        for (to, from) in &self.continued.from {
            let (Some(new), Some(old)) = (self.groups.get(to), self.groups.get(from)) else {
                continue;
            };
            if !new.ctx.i_am_member() || !old.ctx.i_am_member() {
                continue;
            }
            for peer in &old.members {
                let lacks = (self.members.get(peer))
                    .is_some_and(|m| new.ctx.is_member_device(&m.device))
                    && !new.members.contains(peer);
                // One long log at a time to each: the receiver keeps the parts of one.
                let busy = self.continued.sending.keys().any(|(p, _)| p == peer);
                if lacks
                    && !busy
                    && self.continued.is_due(*peer, *to)
                    && !due.iter().any(|(p, _)| p == peer)
                    && self.takes_continued(peer)
                {
                    due.push((*peer, *to));
                }
            }
        }
        for (peer, to) in due {
            let offering = Offering::new(self.groups[&to].ctx.encoded_parts());
            self.continued
                .sent
                .insert((peer, to), (Instant::now(), false));
            self.continued.sending.insert((peer, to), offering);
            self.send_continued(peer, to);
        }
    }

    /// Sends the next part of the new group `to` to `peer`, if one is left.
    fn send_continued(&mut self, peer: PeerId, to: GroupId) {
        let part = (self.continued.sending.get(&(peer, to))).and_then(Offering::part);
        let (Some((entries, part)), Some(from)) = (part, self.continued.from.get(&to)) else {
            self.continued.sending.remove(&(peer, to));
            return;
        };
        let request = MemberRequest::Continued {
            group_id: from.as_bytes().to_vec(),
            entries,
            declined: None,
            part,
        };
        self.request(peer, request, Pending::Continued(to));
    }

    /// `peer` took the part of the new group `to` it was sent, refused it, or never
    /// answered (`None`). One it did not take is offered again at a later heartbeat.
    pub(super) fn continued_answered(&mut self, peer: PeerId, to: GroupId, taken: Option<bool>) {
        let Some(offering) = self.continued.sending.get_mut(&(peer, to)) else {
            return;
        };
        if offering.answered(taken) {
            self.send_continued(peer, to);
        } else {
            self.continued.sending.remove(&(peer, to));
            self.continued.sent.remove(&(peer, to));
        }
    }

    /// A member sends a group that goes on from the one named, or the `Leave` with which it
    /// declines one.
    pub(super) fn on_continued_request(
        &mut self,
        peer: PeerId,
        group_id: Vec<u8>,
        entries: Vec<ByteBuf>,
        declined: Option<ByteBuf>,
        part: Option<(u32, u32)>,
    ) -> MemberResponse {
        let Some(from) = group_of(&group_id).filter(|g| self.is_member_of(g, &peer)) else {
            return MemberResponse::Refused;
        };
        let slot = &self.groups[&from];
        let Some(by) = self.members.get(&peer).map(|m| m.device) else {
            return MemberResponse::Refused;
        };
        // Not over the two-person group of a chat or a call, which nobody continues.
        if slot.call || slot.direct || !slot.ctx.i_am_member() || self.events.full() {
            return MemberResponse::Refused;
        }
        let entries: Vec<Vec<u8>> = entries.into_iter().map(ByteBuf::into_vec).collect();
        let first = entries.first().and_then(|e| Entry::decode(e).ok());
        let Some(to) = first.map(|e| e.group_id).filter(|to| *to != from) else {
            return MemberResponse::Refused;
        };
        let now = Instant::now();
        if !self.limits.take_friend_offer(by, now) {
            return MemberResponse::Refused;
        }
        let whole = match part {
            None => entries,
            Some((index, count)) => {
                let offers = &mut self.continued.offers_in;
                match offers.take_part(by, to, index, count, entries, now) {
                    OfferPart::Kept => return MemberResponse::Ack,
                    OfferPart::Refused => return MemberResponse::Refused,
                    OfferPart::Whole(entries) => entries,
                }
            }
        };
        match self.on_group_offer(peer, by, whole, declined, Some(from)) {
            FriendResponse::Ack => MemberResponse::Ack,
            _ => MemberResponse::Refused,
        }
    }

    /// Sends signed entries of a group (a `Leave` that declines it) to the devices among
    /// `to` met as members of a group and not as friends, which get them as such (see
    /// [`Self::give_entries`]).
    pub(super) fn give_to_members(
        &mut self,
        to: &[DevicePublicKey],
        entries: &[ByteBuf],
        declined: Option<&ByteBuf>,
    ) {
        let friends: HashSet<PeerId> = self.friend_peers(to).into_iter().collect();
        let mut due = Vec::new();
        for (group, slot) in &self.groups {
            for peer in &slot.members {
                let wanted = (self.members.get(peer)).is_some_and(|m| to.contains(&m.device));
                if wanted
                    && !slot.call
                    && !slot.direct
                    && !friends.contains(peer)
                    && !due.iter().any(|(p, _)| p == peer)
                    && self.takes_continued(peer)
                {
                    due.push((*peer, *group));
                }
            }
        }
        for (peer, group) in due {
            let request = MemberRequest::Continued {
                group_id: group.as_bytes().to_vec(),
                entries: entries.to_vec(),
                declined: declined.cloned(),
                part: None,
            };
            self.request(peer, request, Pending::Declined);
        }
    }
}
