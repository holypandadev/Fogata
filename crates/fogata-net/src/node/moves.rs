//! Groups that moved to a new log (a `Moved` entry, from level five; see
//! [`fogata_state::Moved`]): the first member moving a full group (or, from level seven,
//! any manager), members following it, and what the old log keeps doing meanwhile.
//!
//! - The member moving it writes the new log and the `Moved` entry on its live copy
//!   ([`Node::move_group`]), runs the new group at once and sends the entry to the members,
//!   as any other.
//! - A member whose copy applies a move asks a member of the old group for the new log's
//!   start ([`MemberRequest::MovedLog`]), the entries before and with the one the move names,
//!   one member at a time, of those at capability level five. Judged away from the loop
//!   (see judging.rs), the start is taken only if it gives the old group as the move saw it
//!   ([`fogata_state::GroupLog::follows`]): the node then runs the new group, which brings
//!   the rest of its log as any group does, and tells the application
//!   ([`NodeEvent::GroupMoved`]). A start that is not that group is the mover's own doing
//!   (what the move names cannot be changed on the way): it is refused for good and told
//!   once ([`NodeEvent::MoveRefused`]). A member that answers with nothing usable is not
//!   asked again until every other was.
//! - Where the new log is not the group, or no member asked has it, the move leads nowhere: a
//!   member above its author may move the group over it, and any member go on in a new group
//!   (see continued.rs). One member's word is not enough for that until it was given for half
//!   an hour ([`IN_VAIN_ALONE`]), and a new log that only lacks this device does exist: it is
//!   never moved over (audit 23-Dec, M1).
//! - The old group keeps running, writing nothing, so its log reaches members that were
//!   away and this device answers their asks for the new log; the application stops it
//!   after a while.
//! - The member that moved it writes again in the new log who entries written apart from the move
//!   took out or brought in ([`fogata_state::GroupLog::again_after_move`]), each time the
//!   old log changes; the first member of the new log, a removal of a member above the
//!   manager that moved it.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use fogata_crypto::{DevicePublicKey, GroupId};
use fogata_proto::{MemberRequest, MemberResponse};
use fogata_state::{Entry, EntryHash, GroupLog, Level, Moved, NOT_THE_SAME_GROUP};
use libp2p::PeerId;

use super::{Node, Pending, judging::Job, members::group_of, now_ms};
use crate::{NodeEvent, group::GroupSetup};

/// Most entries, and bytes, of a new log taken from a member: twice what a log at level
/// five holds at most (its ceiling, slack and reserve), since a device let in apart from the
/// move is sent the whole new log.
const MAX_START_ENTRIES: usize = 8192;
const MAX_START_BYTES: usize = 8 * 1024 * 1024;

/// An ask for a new log, all its parts, given up when not done in this long, and another
/// member asked.
const ASK_FOR: Duration = Duration::from_secs(300);

/// Once every member was asked and none gave a new log that lets this device in, the next
/// round waits this long, twice as long after each such round, up to [`QUIET_AT_MOST`].
const QUIET_FIRST: Duration = Duration::from_secs(60);
const QUIET_AT_MOST: Duration = Duration::from_secs(3600);

/// How many rounds of asks in vain say that nobody has a new log: the second starts a while
/// after the first, so that a member that was only slower to get it is asked again.
const IN_VAIN: u32 = 2;

/// And how many when only one member was met, and others may have the log: about half an
/// hour, as each round waits twice as long as the one before.
const IN_VAIN_ALONE: u32 = 6;

/// What an ask for a new log is charged at least, answered or not: it works out the start.
const ASK_COSTS: usize = 4096;

/// Following a group's move, kept with the old group.
#[derive(Default)]
pub(super) struct Following {
    /// The member asked now, and what it gave so far.
    asking: Option<Asking>,
    /// The start is being judged (see judging.rs).
    judging: bool,
    /// Members that gave nothing usable: asked again only once every other one was.
    tried: HashSet<PeerId>,
    /// The new log a move names is not the group as the move saw it: refused for good, and
    /// told once. Another move that applies later is followed as any.
    refused: Option<GroupId>,
    /// The heads of the old log and the new one (their digests) when this device last
    /// wrote again in the new log what was written apart from the move, as its first
    /// member: done again only once either changes (a member gone makes room, say).
    again_for: Option<(Vec<u8>, Vec<u8>)>,
    /// The new log asked for in those rounds: another starts its own.
    asked_for: Option<GroupId>,
    /// Rounds over every member that gave nothing usable, and when the next may start.
    rounds: u32,
    quiet_until: Option<Instant>,
    /// The members able to answer when the wait started: one that comes after is asked
    /// without waiting.
    quiet_for: HashSet<PeerId>,
    /// A member answered in this round, with nothing usable: a round of lost asks (a link
    /// that comes and goes) does not make the next wait longer.
    in_vain: bool,
    /// The devices that answered with nothing usable, in any round.
    refusers: HashSet<DevicePublicKey>,
    /// A member gave the new log, the group as the move saw it, but without this device: it
    /// exists, and others follow it.
    exists: bool,
    /// The application was told that the move leads nowhere ([`NodeEvent::MoveRefused`]).
    told: bool,
    /// This device ran the new log, in this run: never asked for again, even once it
    /// stops (left, say), and told to core once.
    followed: bool,
    /// The heads of the old log and the new one (their digests) when the new log, run
    /// another way, was last judged here without being followed: judged again only once
    /// either changes, as the verdict would be the same.
    local_for: Option<(Vec<u8>, Vec<u8>)>,
    /// The new log waits for the person here (an invitation, see [`crate::WaitsForYes`]):
    /// not asked for again in this run, and followed only once it is run another way.
    waits: bool,
    /// The new log this device runs for the move: the one it moved the group to itself
    /// ([`Node::move_group`]), or the one it followed ([`Node::start_judged`]). From level
    /// seven another manager may move it at the same time, and the common order applies one
    /// move only: if that is the other, this one gives way ([`Node::give_way`]), whether
    /// this device made the move that lost or followed it first (it came first here, or was
    /// run here at a start). Audit 21-Dec, CS101.
    ours: Option<GroupId>,
    /// Another move applies than the one to `ours`: the new log being asked for in its place.
    /// `ours` keeps running until that one is followed ([`Node::start_judged`]): which move
    /// applies can change again (its author leaves, say), and a log let go of before the
    /// other was had would be had by nobody (audit 21-Dec, NW204).
    instead: Option<GroupId>,
    /// Of the moves here that do not apply and whose new log runs, whether that log is the one
    /// they lead to (see [`Node::stays_where_it_went`]): it never changes once judged.
    led: HashMap<EntryHash, bool>,
}

struct Asking {
    peer: PeerId,
    to: GroupId,
    /// The entry the next part starts at.
    from: u32,
    entries: Vec<Vec<u8>>,
    bytes: usize,
    since: Instant,
}

/// What judging a new log's start came to.
pub(super) enum StartVerdict {
    /// It is the group as the move saw it: the new log, made of it.
    Follows(Box<GroupLog>),
    /// It is not: the mover's own doing. With the new group's id the move named.
    NotTheGroup(GroupId),
    /// It lacks what the move names: the member that sent it gave nothing usable.
    Unusable,
}

/// Judges the start `entries` of the log `old` moved to (see the module's doc).
pub(super) fn judge_start(old: &GroupLog, to: GroupId, entries: &[Vec<u8>]) -> StartVerdict {
    let mut new = GroupLog::empty(to);
    new.insert_all(entries.iter().filter_map(|bytes| Entry::decode(bytes).ok()));
    match old.follows(&new) {
        Ok(()) => {
            drop(new.state());
            StartVerdict::Follows(Box::new(new))
        }
        Err(NOT_THE_SAME_GROUP) => StartVerdict::NotTheGroup(to),
        Err(_) => StartVerdict::Unusable,
    }
}

impl super::GroupSlot {
    /// Whether the move that applies here leads nowhere, as far as this device can tell: its
    /// new log is not the group, or every member met was asked for it [`IN_VAIN`] times and
    /// none has it, or none has one that lets this device in (a move to a log that never was,
    /// or whose author went away before anyone had it; audit 22-Dec, M1). Said by two members,
    /// or by all there are but the one that moved it; by one of more, only after
    /// [`IN_VAIN_ALONE`] rounds: it may be the one that did not get it yet, or not want it
    /// had (audit 23-Dec, M1).
    pub(super) fn leads_nowhere(&self) -> bool {
        let following = &self.following;
        !following.followed
            && self.ctx.moved().is_some_and(|(hash, m)| {
                following.refused == Some(m.to)
                    || (following.asked_for == Some(m.to)
                        && following.rounds >= IN_VAIN
                        && (following.rounds >= IN_VAIN_ALONE
                            || following.refusers.len() >= 2
                            || self.all_refused(&hash)))
            })
    }

    /// Whether every member but this device and the one that wrote the move `hash` was asked
    /// for its new log and gave nothing usable.
    fn all_refused(&self, hash: &EntryHash) -> bool {
        let log = self.ctx.log();
        let mover = log.get(hash).map(|e| e.author);
        (log.state().members.keys())
            .filter(|k| **k != self.me && Some(**k) != mover)
            .all(|k| self.following.refusers.contains(k))
    }

    /// Whether this device may move the group again, over a move that applies and leads
    /// nowhere (audit 21-Dec, CS203). Not over one whose new log a member has: that this
    /// device is not in it yet undoes nothing for those that are (audit 23-Dec, M1).
    pub(super) fn moves_over(&self) -> bool {
        self.leads_nowhere() && !self.following.exists && self.ctx.log().may_move_over(&self.me)
    }

    /// Judging the new log `peer` sent for this group ended with nothing (it failed): it
    /// may be asked for again, of another member first. `local` when it was the copy run
    /// here, which no member sent.
    pub(super) fn following_judged(&mut self, peer: PeerId, local: bool) {
        self.following.judging = false;
        if !local {
            self.following.tried.insert(peer);
        }
    }
}

impl Node {
    /// Moves `group` to a new log, as its first member (see the module's doc). Returns the
    /// new group's id.
    pub(super) fn move_group(
        &mut self,
        group: GroupId,
        keep: crate::KeepNewLog,
    ) -> Result<GroupId, String> {
        let slot = self.groups.get_mut(&group).ok_or("no such group")?;
        let over = slot.moves_over();
        let (new, moved) = slot.ctx.move_group(now_ms(), over, keep)?;
        let to = new.group_id();
        // One followed or made before, which lost to the move this one goes over.
        let lost = slot.following.ours;
        slot.following = Following {
            followed: true,
            ours: Some(to),
            ..Following::default()
        };
        // The new group first: the old one, moved, then asks nobody for it.
        self.add_group(GroupSetup::Member(new.clone()));
        self.let_go_of_lost(group, lost, to);
        self.after_group_change(group, vec![moved], None);
        self.emit(NodeEvent::GroupMoved {
            from: group,
            log: new,
        });
        Ok(to)
    }

    /// Answers a member's ask for the start of the log its group moved to.
    pub(super) fn on_moved_log_request(
        &mut self,
        peer: PeerId,
        group_id: Vec<u8>,
        from: u32,
    ) -> MemberResponse {
        let Some(group) = group_of(&group_id) else {
            return MemberResponse::Refused;
        };
        if !self.is_member_of(&group, &peer) {
            return MemberResponse::Refused;
        }
        let Some((_, moved)) = self.groups.get(&group).and_then(|s| s.ctx.moved()) else {
            return MemberResponse::Refused;
        };
        if !self.groups.contains_key(&moved.to) {
            return MemberResponse::Refused;
        }
        let Some(device) = self.may_serve(peer) else {
            return MemberResponse::Refused;
        };
        let (entries, more) =
            self.groups[&moved.to]
                .ctx
                .start_for_move(&moved.setup, &device, from);
        let bytes: usize = entries.iter().map(Vec::len).sum();
        self.charge_served(device, bytes.max(ASK_COSTS));
        if entries.is_empty() {
            return MemberResponse::Refused;
        }
        MemberResponse::MovedLog {
            entries: entries.into_iter().map(Into::into).collect(),
            more,
        }
    }

    /// For each group here that moved: asks a member for the new log while this device
    /// does not run it, and as the first member of the new log, writes again there what
    /// was written apart from the move. At each heartbeat, and when a group's log changes.
    pub(super) fn follow_moves(&mut self) {
        let moved: Vec<GroupId> = self
            .groups
            .iter()
            .filter(|(_, s)| s.ctx.moved().is_some())
            .map(|(g, _)| *g)
            .collect();
        for group in moved {
            self.follow_move(group);
        }
    }

    /// [`Self::follow_moves`] for one group, when it moved.
    pub(super) fn follow_move(&mut self, group: GroupId) {
        let Some(to) = (self.groups.get(&group))
            .and_then(|s| s.ctx.moved())
            .map(|(_, m)| m.to)
        else {
            return;
        };
        if self.stays_where_it_went(group, to) {
            return;
        }
        if let Some(slot) = self.groups.get_mut(&group)
            && slot.following.refused.is_some_and(|refused| refused != to)
        {
            // Another move applies now than the one refused.
            slot.following = Following {
                ours: slot.following.ours,
                instead: slot.following.instead,
                ..Following::default()
            };
        }
        let following = &self.groups[&group].following;
        match (following.ours, following.instead) {
            (Some(ours), instead) if ours != to && instead != Some(to) => {
                self.look_for_other(group, ours, to);
            }
            // The move followed first applies again: it runs still.
            (Some(ours), Some(_)) if ours == to => {
                if let Some(slot) = self.groups.get_mut(&group) {
                    slot.following = Following {
                        followed: true,
                        ours: Some(ours),
                        ..Following::default()
                    };
                }
            }
            _ => {}
        }
        let Some((_, moved)) = self.groups.get(&group).and_then(|s| s.ctx.moved()) else {
            return;
        };
        let Some(new) = self.groups.get(&moved.to) else {
            self.ask_for_moved_log(group, moved.to);
            return;
        };
        let slot = &self.groups[&group];
        if slot.following.followed {
            self.again_after_move(group, moved.to);
            return;
        }
        // Run another way (an invite to it, say), or at a start: judged as one a member sent
        // would be, and core told the group moved there once in a run (see
        // [`Self::start_judged`]). Not while it is only being joined.
        if new.ctx.joining().is_some() || slot.following.refused.is_some() || slot.following.judging
        {
            return;
        }
        // Run while this device leaves it: left, it is not followed again in this run.
        if !new.ctx.i_am_member() {
            if let Some(slot) = self.groups.get_mut(&group) {
                slot.following.followed = true;
                slot.following.asking = None;
            }
            return;
        }
        let heads = (slot.ctx.heads_digest(), new.ctx.heads_digest());
        if slot.following.local_for.as_ref() == Some(&heads) {
            return;
        }
        let entries = (new.ctx.log().start_for_move(&moved.setup, &slot.me).iter())
            .map(|e| e.encode())
            .collect();
        let job = Job::Moved {
            old: slot.ctx.log().clone(),
            to: moved.to,
            entries,
        };
        let me = self.local_peer();
        let queued = self.judging.add(me, group, job);
        if let Some(slot) = self.groups.get_mut(&group) {
            // The new log runs here: a member is no longer asked for it.
            slot.following.asking = None;
            slot.following.judging = queued;
            if queued {
                slot.following.local_for = Some(heads);
            }
        }
    }

    /// The move of `group` to `ours`, made or followed here, lost to another made apart from
    /// it, to `to` (from level seven any manager moves a nearly full log, and one move
    /// applies only): the one that applies is asked for, as any member follows one. `ours`
    /// stops running once that one is followed ([`Self::start_judged`]); core is told then
    /// ([`NodeEvent::GroupMoved`]), and gives up its record of `ours`.
    fn look_for_other(&mut self, group: GroupId, ours: GroupId, to: GroupId) {
        tracing::info!(
            "the move of {group:?} made or followed here lost to another: that one is asked for"
        );
        if let Some(slot) = self.groups.get_mut(&group) {
            slot.following = Following {
                ours: Some(ours),
                instead: Some(to),
                ..Following::default()
            };
        }
    }

    /// Whether this device stays in a new log of `group` it runs, though the move to another,
    /// `to`, applies: that one was made by a device which is no longer in the log this one
    /// went to. A manager removed there could otherwise sign a move onto the old log, where it
    /// still manages, and take everyone back to a group it is in (audit 21-Dec, CS201).
    /// Only a log the group did move to counts, as one followed does
    /// ([`GroupLog::leads_to`]): a `Moved` naming any other group that runs here (a direct
    /// chat, say) keeps nobody in the old log (audit 22-Dec, M3).
    fn stays_where_it_went(&mut self, group: GroupId, to: GroupId) -> bool {
        let slot = &self.groups[&group];
        let Some((hash, _)) = slot.ctx.moved() else {
            return false;
        };
        let log = slot.ctx.log();
        let Some(mover) = log.get(&hash).map(|e| e.author) else {
            return false;
        };
        let went: Vec<(EntryHash, GroupId)> = (log.entries())
            .filter_map(|e| Moved::of(&e.body).map(|m| (e.hash(), m.to)))
            .filter(|(_, went)| *went != to)
            .filter(|(_, went)| {
                self.groups.get(went).is_some_and(|went| {
                    went.ctx.joining().is_none()
                        && went.ctx.i_am_member()
                        && !went.ctx.log().state().is_member(&mover)
                })
            })
            .collect();
        went.into_iter().any(|(hash, went)| {
            let slot = &self.groups[&group];
            if let Some(led) = slot.following.led.get(&hash) {
                return *led;
            }
            let led = slot.ctx.log().leads_to(&hash, self.groups[&went].ctx.log());
            if let Some(slot) = self.groups.get_mut(&group) {
                slot.following.led.insert(hash, led);
            }
            led
        })
    }

    /// See [`crate::NodeHandle::hold_move`].
    pub(super) fn hold_move(&mut self, from: GroupId, to: GroupId) {
        // Taken meanwhile (the person said yes before this came): kept running, and the move
        // told again if it was followed from a group taken too, so that it is noted. One
        // from a group that waits for the person is not told again: it would be held again.
        let checks = crate::locked(&self.waits_for_yes);
        let taken = |group: &GroupId| checks.taken.as_ref().is_some_and(|t| t(group));
        let (taken, from_taken) = (self.groups.contains_key(&to) && taken(&to), taken(&from));
        drop(checks);
        if taken {
            tracing::info!("{to:?} was taken before its hold came: it keeps running");
            if from_taken && (self.groups.get(&from)).is_some_and(|s| s.following.followed) {
                let log = self.groups[&to].ctx.log().clone();
                self.emit(NodeEvent::GroupMoved { from, log });
            }
            return;
        }
        if let Some(slot) = self.groups.get_mut(&from) {
            slot.following.followed = false;
            slot.following.waits = true;
            slot.following.asking = None;
            slot.following.local_for = None;
        }
        self.drop_group(to);
    }

    /// See [`Self::follow_moves`].
    fn again_after_move(&mut self, group: GroupId, to: GroupId) {
        let (Some(old), Some(new)) = (self.groups.get(&group), self.groups.get(&to)) else {
            return;
        };
        let heads = (old.ctx.heads_digest(), new.ctx.heads_digest());
        if old.following.again_for.as_ref() == Some(&heads) {
            return;
        }
        // The new group's slot out of the map for a moment, so the old log is read where it
        // is, not copied: nothing else runs meanwhile.
        let Some(mut new) = self.groups.remove(&to) else {
            return;
        };
        let written = new
            .ctx
            .again_after_move(self.groups[&group].ctx.log(), now_ms());
        self.groups.insert(to, new);
        // Keyed on the new log with what it wrote, so the next heartbeat does not do it
        // again for that, and one that could not all be written is tried again only once
        // either log changed: it would fail the same way.
        let heads = (heads.0, self.groups[&to].ctx.heads_digest());
        if let Some(old) = self.groups.get_mut(&group) {
            old.following.again_for = Some(heads);
        }
        if !written.is_empty() {
            self.after_group_change(to, written, None);
        }
    }

    /// See [`Self::follow_moves`].
    fn ask_for_moved_log(&mut self, group: GroupId, to: GroupId) {
        let Some(slot) = self.groups.get(&group) else {
            return;
        };
        let following = &slot.following;
        if following.followed || following.refused.is_some() || following.judging || following.waits
        {
            return;
        }
        if following
            .asking
            .as_ref()
            .is_some_and(|a| a.since.elapsed() < ASK_FOR)
        {
            return;
        }
        // Members whose copy judges at five: only they know the ask.
        let able: Vec<PeerId> = slot
            .members
            .iter()
            .filter(|p| {
                self.peer_level(p)
                    .is_some_and(|l| crate::caps::judges_at(l, Level::Five))
            })
            .copied()
            .collect();
        let quiet = following.quiet_until.is_some_and(|q| Instant::now() < q);
        if quiet && able.iter().all(|p| following.quiet_for.contains(p)) {
            return;
        }
        let slot = self.groups.get_mut(&group).expect("checked above");
        if slot.following.asked_for != Some(to) {
            let following = &mut slot.following;
            following.asked_for = Some(to);
            following.rounds = 0;
            following.refusers.clear();
            following.exists = false;
            following.told = false;
        }
        if let Some(asking) = slot.following.asking.take() {
            slot.following.tried.insert(asking.peer);
        }
        // During a wait, only a member that came since is asked.
        let following = &slot.following;
        let mut untried = (able.iter())
            .filter(|p| !following.tried.contains(*p))
            .filter(|p| !quiet || !following.quiet_for.contains(*p));
        let Some(peer) = untried.next().copied() else {
            // Every one that was asked gave nothing usable: each may answer in the next
            // round, after a while. One that is let in apart from the move and never added
            // again in the new log asks a little less each time.
            let following = &mut slot.following;
            if quiet {
                // Those that came during the wait were asked too: they wait with the others,
                // and close no round, or two members that come one after the other would say
                // within seconds that nobody has it (audit 23-Dec, M1).
                following.quiet_for.extend(able);
                following.tried.clear();
                following.in_vain = false;
            } else if !following.tried.is_empty() {
                following.tried.clear();
                let quiet = if std::mem::take(&mut following.in_vain) {
                    following.rounds = following.rounds.saturating_add(1);
                    QUIET_FIRST.saturating_mul(1 << (following.rounds - 1).min(16))
                } else {
                    QUIET_FIRST
                };
                following.quiet_until = Some(Instant::now() + quiet.min(QUIET_AT_MOST));
                following.quiet_for = able.iter().copied().collect();
            }
            self.tell_nowhere(group);
            return;
        };
        slot.following.asking = Some(Asking {
            peer,
            to,
            from: 0,
            entries: Vec::new(),
            bytes: 0,
            since: Instant::now(),
        });
        self.request(
            peer,
            MemberRequest::MovedLog {
                group_id: group.as_bytes().to_vec(),
                from: 0,
            },
            Pending::MovedLog(group, 0),
        );
    }

    /// Tells the application, once, that the move of `group` leads nowhere, when it does: the
    /// person may now do something about it.
    fn tell_nowhere(&mut self, group: GroupId) {
        let Some(slot) = self.groups.get_mut(&group) else {
            return;
        };
        if !slot.following.told && slot.leads_nowhere() {
            slot.following.told = true;
            self.emit(NodeEvent::MoveRefused { group });
        }
    }

    /// A member answered this device's ask for part `from` of the start of the log
    /// `group` moved to.
    pub(super) fn on_moved_log_answer(
        &mut self,
        peer: PeerId,
        group: GroupId,
        from: u32,
        response: MemberResponse,
    ) {
        let Some(slot) = self.groups.get_mut(&group) else {
            return;
        };
        let Some(asking) = slot
            .following
            .asking
            .as_mut()
            .filter(|a| a.peer == peer && a.from == from)
        else {
            return;
        };
        let MemberResponse::MovedLog { entries, more } = response else {
            self.moved_log_lost(group, peer, true);
            return;
        };
        let count = entries.len();
        asking.bytes += entries.iter().map(|e| e.len()).sum::<usize>();
        asking
            .entries
            .extend(entries.into_iter().map(|e| e.into_vec()));
        let too_much = asking.entries.len() > MAX_START_ENTRIES || asking.bytes > MAX_START_BYTES;
        // Each part holds something and the next starts right after it: a member that sends
        // parts that hold nothing would keep the ask for ever.
        let after = (asking.from as usize).saturating_add(count);
        match more {
            _ if too_much || count == 0 => self.moved_log_lost(group, peer, true),
            Some(next) if next as usize == after => {
                asking.from = next;
                self.request(
                    peer,
                    MemberRequest::MovedLog {
                        group_id: group.as_bytes().to_vec(),
                        from: next,
                    },
                    Pending::MovedLog(group, next),
                );
            }
            Some(_) => self.moved_log_lost(group, peer, true),
            None => {
                let Some(asking) = slot.following.asking.take() else {
                    return;
                };
                let job = Job::Moved {
                    old: slot.ctx.log().clone(),
                    to: asking.to,
                    entries: asking.entries,
                };
                if self.judging.add(peer, group, job) {
                    slot.following.judging = true;
                } else {
                    // No room to judge it now: another member, or the same one later.
                    slot.following.tried.insert(peer);
                }
            }
        }
    }

    /// The ask for the new log of `group` to `peer` came to nothing (refused, lost, too
    /// much): another member is asked at the next heartbeat.
    /// `in_vain` when the member answered (with nothing usable), not when the ask was lost
    /// on the way.
    pub(super) fn moved_log_lost(&mut self, group: GroupId, peer: PeerId, in_vain: bool) {
        let device = self.members.get(&peer).map(|m| m.device);
        let Some(slot) = self.groups.get_mut(&group) else {
            return;
        };
        if slot
            .following
            .asking
            .as_ref()
            .is_some_and(|a| a.peer == peer)
        {
            slot.following.asking = None;
            slot.following.tried.insert(peer);
            if in_vain {
                slot.following.in_vain = true;
                slot.following.refusers.extend(device);
            }
        }
    }

    /// Stops `lost`, the log of a move of `group` followed or made here before another won,
    /// once the log of that one, `to`, runs: who was taken out of it by this device is taken
    /// out of `to` too, and who was brought in, added (see
    /// [`GroupLog::again_after_lost_into`]).
    fn let_go_of_lost(&mut self, group: GroupId, lost: Option<GroupId>, to: GroupId) {
        let Some(lost) = lost else {
            return;
        };
        let log = self.groups.get(&lost).map(|s| s.ctx.log().clone());
        self.drop_group(lost);
        let old = self.groups.get(&group).map(|s| s.ctx.log().clone());
        let Some(((log, old), new)) = log.zip(old).zip(self.groups.get_mut(&to)) else {
            return;
        };
        if new.ctx.joining().is_none() && new.ctx.i_am_member() {
            let written = new.ctx.again_after_lost(&old, &log, now_ms());
            if !written.is_empty() {
                self.after_group_change(to, written, None);
            }
        }
    }

    /// Takes what judging the start `peer` sent of the log `group` moved to came to.
    pub(super) fn start_judged(&mut self, peer: PeerId, group: GroupId, verdict: StartVerdict) {
        // The copy run here, judged: no member to try another time.
        let local = peer == self.local_peer();
        let device = self.members.get(&peer).map(|m| m.device);
        // A new log not run here that waits for the person is not run by following it.
        let waits = matches!(&verdict, StartVerdict::Follows(new)
            if !self.groups.contains_key(&new.group_id())
                && crate::locked(&self.waits_for_yes).waits.as_ref().is_some_and(|w| w(new)));
        let Some(slot) = self.groups.get_mut(&group) else {
            return;
        };
        slot.following.judging = false;
        // Followed already, with another verdict in between (a member's start and the copy
        // run here, say): told once, and a new log left since is not run again.
        if slot.following.followed {
            return;
        }
        match verdict {
            // What the member sent does not let this device in yet: it was let into the old
            // group apart from the move, and the first member has not added it here again.
            StartVerdict::Follows(new) if !new.state().is_member(&slot.me) => {
                slot.following.exists |= slot.following.asked_for == Some(new.group_id());
                if !local {
                    slot.following.tried.insert(peer);
                    slot.following.in_vain = true;
                    slot.following.refusers.extend(device);
                }
            }
            StartVerdict::Follows(new) => {
                let to = new.group_id();
                // Still the move here, and the new group not run yet.
                if !slot.ctx.moved().is_some_and(|(_, m)| m.to == to) {
                    return;
                }
                if waits {
                    tracing::info!("{group:?} moved to {to:?}, an invitation here: waiting");
                    slot.following.waits = true;
                    return;
                }
                slot.following.rounds = 0;
                slot.following.followed = true;
                slot.following.instead = None;
                let lost = slot.following.ours.replace(to).filter(|ours| *ours != to);
                // Run already, another way: that is the new log core is told of.
                if let Some(running) = self.groups.get(&to) {
                    let log = running.ctx.log().clone();
                    self.emit(NodeEvent::GroupMoved { from: group, log });
                    self.let_go_of_lost(group, lost, to);
                    return;
                }
                tracing::info!("{group:?} moved to {to:?}: following it");
                self.add_group(GroupSetup::Member((*new).clone()));
                self.emit(NodeEvent::GroupMoved {
                    from: group,
                    log: *new,
                });
                self.let_go_of_lost(group, lost, to);
            }
            StartVerdict::NotTheGroup(to) => {
                // Judged for a move that still applies here.
                let still = slot.ctx.moved().is_some_and(|(_, m)| m.to == to);
                if still && slot.following.refused != Some(to) {
                    slot.following.refused = Some(to);
                    tracing::warn!(
                        "{group:?} moved to a log that is not the group as it was; staying"
                    );
                    self.tell_nowhere(group);
                }
            }
            StartVerdict::Unusable if local => {}
            StartVerdict::Unusable => {
                slot.following.tried.insert(peer);
                slot.following.in_vain = true;
                slot.following.refusers.extend(device);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc, time::Duration};

    use super::*;
    use crate::{
        NodeConfig, NodeEvents, NodeHandle, Path,
        caps::{CAPS_LEVEL, caps_protocol},
        node::{Member, start, tests::inspect},
    };
    use fogata_crypto::DeviceIdentity;

    fn node(identity: &Arc<DeviceIdentity>, log: &GroupLog) -> (NodeHandle, NodeEvents) {
        start(NodeConfig {
            identity: identity.clone(),
            groups: vec![GroupSetup::Member(log.clone())],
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
        .unwrap()
    }

    /// `peer`, the device `device` at this version's level, a verified member of `group`.
    fn member(n: &mut Node, group: GroupId, peer: PeerId, device: DevicePublicKey) {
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
        n.groups.get_mut(&group).unwrap().members.insert(peer);
        crate::locked(&n.advertised).insert(peer, HashSet::from([caps_protocol(CAPS_LEVEL)]));
    }

    /// Keeps nothing: these nodes have no disk.
    fn keep() -> crate::KeepNewLog {
        Box::new(|_| Ok(()))
    }

    /// Ana (first) and Bea, at level five.
    fn group() -> (Arc<DeviceIdentity>, Arc<DeviceIdentity>, GroupLog) {
        let ana = Arc::new(DeviceIdentity::generate().unwrap());
        let bea = Arc::new(DeviceIdentity::generate().unwrap());
        let mut log = GroupLog::create(&ana, "friends", 1).unwrap();
        log.add(&ana, bea.public_key(), "Bea", 2).unwrap();
        log.raise_level(&ana, Level::Five, 3).unwrap();
        (ana, bea, log)
    }

    /// Bea's node, holding `moved` (a copy of the group with its move): it asks Ana for the
    /// new log, and the ask is what it waits on.
    async fn bea_gets_the_move(
        bea: &NodeHandle,
        group: GroupId,
        ana_peer: PeerId,
        ana: DevicePublicKey,
        moved: GroupLog,
    ) {
        let asked = inspect(bea, move |n| {
            member(n, group, ana_peer, ana);
            n.add_group(GroupSetup::Member(moved));
            let asked = n.groups[&group].following.asking.as_ref().map(|a| a.peer);
            let pending = n.pending.values().any(|(p, k)| {
                *p == ana_peer && matches!(k, Pending::MovedLog(g, 0) if *g == group)
            });
            (asked, pending)
        })
        .await;
        assert_eq!(asked, (Some(ana_peer), true));
    }

    /// Bea's node takes `answer` from Ana to its ask (asked again first if a failed dial
    /// let the first go).
    async fn bea_takes(bea: &NodeHandle, group: GroupId, ana_peer: PeerId, answer: MemberResponse) {
        inspect(bea, move |n| {
            let slot = n.groups.get_mut(&group).unwrap();
            slot.following.tried.clear();
            let to = slot.ctx.moved().unwrap().1.to;
            slot.following.asking = Some(Asking {
                peer: ana_peer,
                to,
                from: 0,
                entries: Vec::new(),
                bytes: 0,
                since: Instant::now(),
            });
            n.on_response(ana_peer, Pending::MovedLog(group, 0), answer);
        })
        .await;
    }

    /// Waits until Bea's node runs `to`, or judging what she got came to nothing.
    async fn runs(node: &NodeHandle, group: GroupId, to: GroupId) -> bool {
        for _ in 0..200 {
            let (runs, judging) = inspect(node, move |n| {
                (
                    n.groups.contains_key(&to),
                    n.groups[&group].following.judging,
                )
            })
            .await;
            if runs || !judging {
                return runs;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("still judging");
    }

    fn moved_told(events: &mut NodeEvents) -> (Option<GroupId>, Option<GroupId>) {
        let (mut moved, mut refused) = (None, None);
        while let Ok(event) = events.try_recv() {
            match event {
                NodeEvent::GroupMoved { log, .. } => moved = Some(log.group_id()),
                NodeEvent::MoveRefused { group } => refused = Some(group),
                _ => {}
            }
        }
        (moved, refused)
    }

    /// The first member moves the group, only once it kept the new log; another member that gets the move asks it for the
    /// new log, gets its start, judges it the group it was and runs it, as a member; it is
    /// told once. A peer that is no member, or asks about a group that did not move, gets
    /// nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_member_follows_the_group_to_its_new_log() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, mut ana_events) = node(&ana, &log);
        let (bea_node, mut bea_events) = node(&bea, &log);
        let (ana_peer, bea_peer) = (PeerId::random(), PeerId::random());
        let bea_key = bea.public_key();
        let (to, moved, refused) = inspect(&ana_node, move |n| {
            member(n, x, bea_peer, bea_key);
            // Not moved yet: nothing to give.
            let ask = || MemberRequest::MovedLog {
                group_id: x.as_bytes().to_vec(),
                from: 0,
            };
            let before = n.on_request(bea_peer, ask());
            // A new log that cannot be kept: no move.
            let lost: crate::KeepNewLog = Box::new(|_| Err("no room".into()));
            assert!(n.move_group(x, lost).is_err());
            assert!(n.groups[&x].ctx.moved().is_none() && n.groups.len() == 1);
            let to = n.move_group(x, keep()).unwrap();
            // Moved once only.
            assert!(n.move_group(x, keep()).is_err());
            let stranger = n.on_request(PeerId::random(), ask());
            let log = n.groups[&x].ctx.log().clone();
            (to, log, (before, stranger))
        })
        .await;
        assert!(matches!(refused.0, MemberResponse::Refused));
        assert!(matches!(refused.1, MemberResponse::Refused));
        assert_eq!(moved_told(&mut ana_events).0, Some(to));

        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        let answer = inspect(&ana_node, move |n| {
            n.on_request(
                bea_peer,
                MemberRequest::MovedLog {
                    group_id: x.as_bytes().to_vec(),
                    from: 0,
                },
            )
        })
        .await;
        let MemberResponse::MovedLog { entries, more } = &answer else {
            panic!("no start");
        };
        assert!(!entries.is_empty());
        assert_eq!(*more, None);
        bea_takes(&bea_node, x, ana_peer, answer).await;
        assert!(runs(&bea_node, x, to).await);
        let (member, still) = inspect(&bea_node, move |n| {
            (
                n.groups[&to].ctx.i_am_member(),
                n.groups[&x].ctx.moved().map(|(_, m)| m.to),
            )
        })
        .await;
        assert!(member);
        // The old group runs on, for members that were away.
        assert_eq!(still, Some(to));
        assert_eq!(moved_told(&mut bea_events), (Some(to), None));
        // Followed once: a heartbeat asks for nothing more.
        let asked = inspect(&bea_node, move |n| {
            n.follow_moves();
            n.groups[&x].following.asking.is_some()
        })
        .await;
        assert!(!asked);
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// This device's own move loses to another made at the same time (two managers of a
    /// full log at seven; here the first member's other move, which the order puts first
    /// the same way): the move that applies is asked for, of a member, as any member follows
    /// one, and the new log it ran runs until then.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_made_here_that_lost_gives_way_to_the_one_that_applies() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let bea_peer = PeerId::random();
        let bea_key = bea.public_key();
        let ours = inspect(&ana_node, move |n| {
            member(n, x, bea_peer, bea_key);
            n.move_group(x, keep()).unwrap()
        })
        .await;
        // Other moves on the log as it was, until one comes first in the order: about one
        // in sixteen does, so 64 tries missed now and then (1 run in 40); 1024 do not.
        let mut won = None;
        for t in 0..1024 {
            let mut copy = log.clone();
            let new = copy.new_log_for_move(&ana, 1000 + t).unwrap();
            copy.move_to(&ana, &new, 1001 + t).unwrap();
            let to = new.group_id();
            let seen = inspect(&ana_node, move |n| {
                n.add_group(GroupSetup::Member(copy));
                let following = &n.groups[&x].following;
                let asked = following.asking.as_ref().map(|a| (a.peer, a.to));
                let pending = n.pending.values().any(|(p, k)| {
                    *p == bea_peer && matches!(k, Pending::MovedLog(g, 0) if *g == x)
                });
                (
                    n.groups[&x].ctx.moved().map(|(_, m)| m.to),
                    n.groups.contains_key(&ours),
                    asked,
                    pending,
                    following.ours,
                )
            })
            .await;
            if seen.0 == Some(to) {
                won = Some((to, seen));
                break;
            }
            assert_eq!(
                seen.0,
                Some(ours),
                "the move made here applies until one wins"
            );
            assert!(seen.1);
        }
        let (to, (_, runs_ours, asked, pending, kept)) =
            won.expect("no other move came first in 1024");
        assert!(
            runs_ours,
            "kept until the other is had (audit 21-Dec, NW204)"
        );
        assert_eq!(
            asked,
            Some((bea_peer, to)),
            "the move that applies is asked for"
        );
        assert!(pending);
        assert_eq!(kept, Some(ours));
        ana_node.shutdown().await.unwrap();
    }

    /// A member that followed a move which then lost to another made at the same time (the
    /// first one came first here) asks for the one that applies, as the device that made the
    /// losing move does (audit 21-Dec, CS101), and stops running its new log once it follows
    /// the other (NW204).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_followed_here_that_lost_gives_way_to_the_one_that_applies() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, _) = node(&bea, &log);
        let (ana_peer, bea_peer) = (PeerId::random(), PeerId::random());
        let bea_key = bea.public_key();
        let (followed, moved, answer) = inspect(&ana_node, move |n| {
            member(n, x, bea_peer, bea_key);
            let to = n.move_group(x, keep()).unwrap();
            let answer = n.on_request(
                bea_peer,
                MemberRequest::MovedLog {
                    group_id: x.as_bytes().to_vec(),
                    from: 0,
                },
            );
            (to, n.groups[&x].ctx.log().clone(), answer)
        })
        .await;
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        bea_takes(&bea_node, x, ana_peer, answer).await;
        assert!(
            runs(&bea_node, x, followed).await,
            "the first move is followed"
        );
        let mut won = None;
        for t in 0..1024 {
            let mut copy = log.clone();
            let new = copy.new_log_for_move(&ana, 2000 + t).unwrap();
            copy.move_to(&ana, &new, 2001 + t).unwrap();
            let to = new.group_id();
            let seen = inspect(&bea_node, move |n| {
                n.add_group(GroupSetup::Member(copy));
                let following = &n.groups[&x].following;
                let asked = following.asking.as_ref().map(|a| (a.peer, a.to));
                (
                    n.groups[&x].ctx.moved().map(|(_, m)| m.to),
                    n.groups.contains_key(&followed),
                    asked,
                )
            })
            .await;
            if seen.0 == Some(to) {
                won = Some((to, new, seen));
                break;
            }
            assert!(seen.1);
        }
        let (to, new, (_, runs_followed, asked)) = won.expect("no other move came first in 1024");
        assert!(runs_followed, "kept until the other is had");
        assert_eq!(
            asked,
            Some((ana_peer, to)),
            "the move that applies is asked for"
        );
        let answer = MemberResponse::MovedLog {
            entries: (new.entries_in_order().iter())
                .map(|e| e.encode().into())
                .collect(),
            more: None,
        };
        bea_takes(&bea_node, x, ana_peer, answer).await;
        assert!(runs(&bea_node, x, to).await, "the other is followed");
        let still = inspect(&bea_node, move |n| n.groups.contains_key(&followed)).await;
        assert!(!still, "the log of the move that lost stops then");
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// Who this device took out of the log it went to is taken out of the one of the move that
    /// won over it later, once it follows that (audit 22-Dec), and who it brought in there is
    /// added (audit 23-Dec).
    #[tokio::test(flavor = "multi_thread")]
    async fn who_was_taken_out_before_another_move_won_stays_out() {
        let (ana, _, mut log) = group();
        let carla = DeviceIdentity::generate().unwrap().public_key();
        let dora = DeviceIdentity::generate().unwrap().public_key();
        log.add(&ana, carla, "Carla", 4).unwrap();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let me = ana.clone();
        let ours = inspect(&ana_node, move |n| {
            let to = n.move_group(x, keep()).unwrap();
            let mut without = n.groups[&to].ctx.log().clone();
            without.remove(&me, carla, now_ms()).unwrap();
            without.add(&me, dora, "Dora", now_ms()).unwrap();
            n.add_group(GroupSetup::Member(without));
            assert!(!n.groups[&to].ctx.log().state().is_member(&carla));
            to
        })
        .await;
        for t in 0..1024 {
            let mut copy = log.clone();
            let new = copy.new_log_for_move(&ana, 1000 + t).unwrap();
            copy.move_to(&ana, &new, 1001 + t).unwrap();
            let to = new.group_id();
            assert!(new.state().is_member(&carla));
            let won = inspect(&ana_node, move |n| {
                n.add_group(GroupSetup::Member(copy));
                let won = n.groups[&x].ctx.moved().is_some_and(|(_, m)| m.to == to);
                if won {
                    // As a member's start judged good comes back.
                    let verdict = StartVerdict::Follows(Box::new(new));
                    n.start_judged(PeerId::random(), x, verdict);
                }
                won
            })
            .await;
            if won {
                let (still, member, brought) = inspect(&ana_node, move |n| {
                    (
                        n.groups.contains_key(&ours),
                        n.groups[&to].ctx.log().state().is_member(&carla),
                        n.groups[&to].ctx.log().state().is_member(&dora),
                    )
                })
                .await;
                assert!(!still, "the log that lost stops");
                assert!(!member, "Carla is back in");
                assert!(brought, "Dora is left with a log nobody runs");
                ana_node.shutdown().await.unwrap();
                return;
            }
        }
        panic!("no other move came first in 1024");
    }

    /// A move that wins over the one followed here, made by a device taken out of the log
    /// that one went to, takes nobody back: this device stays, and asks for nothing (audit
    /// 21-Dec, CS201).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_by_a_device_removed_since_takes_nobody_back() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        // Followed here: Bea's own log of the group, where Ana, who moved it, is gone since.
        let mut copy = log.clone();
        let mut went = copy.new_log_for_move(&ana, 100).unwrap();
        copy.move_to(&ana, &went, 101).unwrap();
        let followed = went.group_id();
        went.append(&ana, fogata_state::Body::Leave, 102).unwrap();
        let (bea_node, _) = node(&bea, &copy);
        let ana_peer = PeerId::random();
        let ana_key = ana.public_key();
        inspect(&bea_node, move |n| {
            member(n, x, ana_peer, ana_key);
            n.add_group(GroupSetup::Member(went));
        })
        .await;
        for t in 0..1024 {
            let mut other = log.clone();
            let new = other.new_log_for_move(&ana, 2000 + t).unwrap();
            other.move_to(&ana, &new, 2001 + t).unwrap();
            let to = new.group_id();
            let (moved, asked, runs) = inspect(&bea_node, move |n| {
                n.add_group(GroupSetup::Member(other));
                n.follow_moves();
                (
                    n.groups[&x].ctx.moved().map(|(_, m)| m.to),
                    n.groups[&x].following.asking.is_some(),
                    n.groups.contains_key(&followed),
                )
            })
            .await;
            assert!(!asked && runs);
            if moved == Some(to) {
                bea_node.shutdown().await.unwrap();
                return;
            }
        }
        panic!("no other move came first in 1024");
    }

    /// A start that lacks the entry the move names is the sender's fault: the member that
    /// sent it is asked only once every other one was, and the move still counts.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_that_lacks_its_last_entry_is_asked_for_elsewhere() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, mut bea_events) = node(&bea, &log);
        let (ana_peer, bea_peer) = (PeerId::random(), PeerId::random());
        let bea_key = bea.public_key();
        let (to, moved, answer) = inspect(&ana_node, move |n| {
            member(n, x, bea_peer, bea_key);
            let to = n.move_group(x, keep()).unwrap();
            let answer = n.on_request(
                bea_peer,
                MemberRequest::MovedLog {
                    group_id: x.as_bytes().to_vec(),
                    from: 0,
                },
            );
            (to, n.groups[&x].ctx.log().clone(), answer)
        })
        .await;
        let MemberResponse::MovedLog { mut entries, more } = answer else {
            panic!("no start");
        };
        // The start is by time: its last entry is the one the move names.
        entries.pop();
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        bea_takes(
            &bea_node,
            x,
            ana_peer,
            MemberResponse::MovedLog { entries, more },
        )
        .await;
        assert!(!runs(&bea_node, x, to).await);
        let (tried, refused) = inspect(&bea_node, move |n| {
            let f = &n.groups[&x].following;
            (f.tried.contains(&ana_peer), f.refused.is_some())
        })
        .await;
        assert!(tried && !refused);
        assert_eq!(moved_told(&mut bea_events), (None, None));
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// A first member that moves the group to a log that is not the group as it was (by
    /// hand, past the checks of `move_to`): its members refuse it for good, are told once,
    /// and stay where they are.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_to_another_group_is_refused_for_good() {
        let (ana, bea, mut log) = group();
        let x = log.group_id();
        let (bea_node, mut bea_events) = node(&bea, &log);
        let mut other = GroupLog::create(&ana, "not friends", 10).unwrap();
        other.raise_level(&ana, Level::CURRENT, 11).unwrap();
        other.add(&ana, bea.public_key(), "Bea", 12).unwrap();
        let [setup] = other.heads()[..] else {
            unreachable!()
        };
        let body = Moved {
            to: other.group_id(),
            setup,
        }
        .body();
        log.append(&ana, body, 13).unwrap();
        assert!(log.moved().is_some());
        let ana_peer = PeerId::random();
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), log).await;
        let mut start: Vec<Entry> = other.entries_in_order().into_iter().cloned().collect();
        start.sort_by_key(|e| (e.time_ms, e.hash()));
        let answer = MemberResponse::MovedLog {
            entries: start.iter().map(|e| e.encode().into()).collect(),
            more: None,
        };
        bea_takes(&bea_node, x, ana_peer, answer).await;
        assert!(!runs(&bea_node, x, other.group_id()).await);
        let refused = inspect(&bea_node, move |n| {
            let refused = n.groups[&x].following.refused.is_some();
            // Nothing more is asked.
            n.follow_moves();
            (refused, n.groups[&x].following.asking.is_none())
        })
        .await;
        assert_eq!(refused, (true, true));
        assert_eq!(moved_told(&mut bea_events), (None, Some(x)));
        bea_node.shutdown().await.unwrap();
    }

    /// What a member wrote in the old log apart from the move (Bea adds Dan on her copy
    /// before she gets the move) reaches the first member, which adds Dan again in the new
    /// log, once; the old group writes nothing at its heartbeats.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_first_member_writes_again_what_was_written_apart() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let mut beas = log.clone();
        let dan = DeviceIdentity::generate().unwrap().public_key();
        let add = beas.add(&bea, dan, "Dan", 5).unwrap();
        let (ana_node, _) = node(&ana, &log);
        let bea_peer = PeerId::random();
        let bea_key = bea.public_key();
        let (in_new, again, quiet) = inspect(&ana_node, move |n| {
            member(n, x, bea_peer, bea_key);
            let to = n.move_group(x, keep()).unwrap();
            let pushed = n.on_request(
                bea_peer,
                MemberRequest::Push {
                    group_id: x.as_bytes().to_vec(),
                    entries: vec![add.encode().into()],
                },
            );
            assert!(matches!(pushed, MemberResponse::Ack));
            let in_new = n.groups[&to].ctx.log().state().is_member(&dan);
            let len = n.groups[&to].ctx.log().len();
            n.follow_moves();
            let again = n.groups[&to].ctx.log().len() == len;
            let heads = n.groups[&x].ctx.heads();
            n.member_heartbeat();
            (in_new, again, n.groups[&x].ctx.heads() == heads)
        })
        .await;
        assert!(in_new, "Dan is added again in the new log");
        assert!(again, "and only once");
        assert!(quiet, "the old group writes nothing");
        ana_node.shutdown().await.unwrap();
    }

    /// A device let into the old group apart from the move (Bea adds Dan before she gets
    /// it) follows too, once the first member added it again in the new log: what it is sent
    /// is the start and the rest after it, so it is a member of what it takes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_let_in_apart_from_the_move_follows_once_added_again() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let dan = Arc::new(DeviceIdentity::generate().unwrap());
        let mut beas = log.clone();
        beas.add(&bea, dan.public_key(), "Dan", 5).unwrap();
        let (ana_node, _) = node(&ana, &log);
        let (dan_peer, ana_peer) = (PeerId::random(), PeerId::random());
        let (dan_key, beas_log) = (dan.public_key(), beas.clone());
        let (to, moved, answer) = inspect(&ana_node, move |n| {
            let to = n.move_group(x, keep()).unwrap();
            // Bea's copy, apart from the move, reaches Ana.
            n.add_group(GroupSetup::Member(beas_log));
            member(n, x, dan_peer, dan_key);
            let answer = n.on_request(
                dan_peer,
                MemberRequest::MovedLog {
                    group_id: x.as_bytes().to_vec(),
                    from: 0,
                },
            );
            (to, n.groups[&x].ctx.log().clone(), answer)
        })
        .await;
        let (dan_node, mut dan_events) = node(&dan, &beas);
        bea_gets_the_move(&dan_node, x, ana_peer, ana.public_key(), moved).await;
        bea_takes(&dan_node, x, ana_peer, answer).await;
        assert!(runs(&dan_node, x, to).await);
        let member = inspect(&dan_node, move |n| n.groups[&to].ctx.i_am_member()).await;
        assert!(member);
        assert_eq!(moved_told(&mut dan_events), (Some(to), None));
        ana_node.shutdown().await.unwrap();
        dan_node.shutdown().await.unwrap();
    }

    /// A member that answers with parts that hold nothing, or that skip or go back, is let
    /// go at once and another one asked: it cannot keep the ask for ever. One that answers
    /// part by part but never ends is let go once the whole ask took too long.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_member_that_answers_with_nothing_is_let_go() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, _) = node(&bea, &log);
        let ana_peer = PeerId::random();
        let (to, moved, entry) = inspect(&ana_node, move |n| {
            let to = n.move_group(x, keep()).unwrap();
            let entry = n.groups[&to].ctx.log().entries_in_order()[0]
                .encode()
                .into();
            (to, n.groups[&x].ctx.log().clone(), entry)
        })
        .await;
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        let entry: serde_bytes::ByteBuf = entry;
        let answers = [
            // Nothing, with more to come.
            MemberResponse::MovedLog {
                entries: Vec::new(),
                more: Some(0),
            },
            // Nothing, and done.
            MemberResponse::MovedLog {
                entries: Vec::new(),
                more: None,
            },
            // One entry, the next part named back where it started.
            MemberResponse::MovedLog {
                entries: vec![entry.clone()],
                more: Some(0),
            },
            // One entry, the next part named past what it sent.
            MemberResponse::MovedLog {
                entries: vec![entry.clone()],
                more: Some(5),
            },
        ];
        for answer in answers {
            bea_takes(&bea_node, x, ana_peer, answer).await;
            let (asking, tried, judging) = inspect(&bea_node, move |n| {
                let f = &n.groups[&x].following;
                (f.asking.is_some(), f.tried.contains(&ana_peer), f.judging)
            })
            .await;
            assert_eq!((asking, tried, judging), (false, true, false));
        }
        // One part right after the other keeps the ask, but not past its deadline: the
        // deadline is the whole ask's, not each part's. All at once, so a failed dial to
        // Ana cannot let the ask go first.
        let (kept, let_go) = inspect(&bea_node, move |n| {
            let slot = n.groups.get_mut(&x).unwrap();
            slot.following.tried.clear();
            slot.following.asking = Some(Asking {
                peer: ana_peer,
                to,
                from: 0,
                entries: Vec::new(),
                bytes: 0,
                since: Instant::now() - ASK_FOR - Duration::from_secs(1),
            });
            n.on_response(
                ana_peer,
                Pending::MovedLog(x, 0),
                MemberResponse::MovedLog {
                    entries: vec![entry],
                    more: Some(1),
                },
            );
            let kept = n.groups[&x]
                .following
                .asking
                .as_ref()
                .is_some_and(|a| a.from == 1);
            n.follow_move(x);
            // Ana was the only member to ask: the round is over and the next waits.
            let f = &n.groups[&x].following;
            let let_go = f.asking.is_none() && f.quiet_until.is_some() && f.rounds == 1;
            (kept, let_go && !n.groups.contains_key(&to))
        })
        .await;
        assert!(kept && let_go);
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// Once every member was asked and none gave anything usable, the next round waits, and
    /// waits longer each round: a device the new log does not let in asks less and less.
    /// Asks lost on the way (a link that comes and goes) only wait the first while, and a
    /// member able to answer that comes meanwhile is asked at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn asking_every_member_in_vain_waits_longer_each_round() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, _) = node(&bea, &log);
        let ana_peer = PeerId::random();
        let moved = inspect(&ana_node, move |n| {
            n.move_group(x, keep()).unwrap();
            n.groups[&x].ctx.log().clone()
        })
        .await;
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        let waits = inspect(&bea_node, move |n| {
            let mut waits = Vec::new();
            for _ in 0..3 {
                // The ask in vain, then a heartbeat: every member was asked.
                let slot = n.groups.get_mut(&x).unwrap();
                slot.following.asking = None;
                slot.following.tried.insert(ana_peer);
                slot.following.in_vain = true;
                n.follow_move(x);
                let f = &n.groups[&x].following;
                let quiet = f.quiet_until.unwrap();
                waits.push(quiet.duration_since(Instant::now()).as_secs() + 1);
                // Quiet: nothing is asked meanwhile.
                n.follow_move(x);
                assert!(n.groups[&x].following.asking.is_none());
                // Once quiet is over, the ask starts again.
                n.groups.get_mut(&x).unwrap().following.quiet_until = Some(Instant::now());
                n.follow_move(x);
                assert_eq!(
                    n.groups[&x].following.asking.as_ref().map(|a| a.peer),
                    Some(ana_peer)
                );
            }
            // A round of asks lost on the way waits the first while, and leaves the count.
            n.groups.get_mut(&x).unwrap().following.asking = None;
            n.moved_log_lost(x, ana_peer, false);
            let slot = n.groups.get_mut(&x).unwrap();
            slot.following.tried.insert(ana_peer);
            n.follow_move(x);
            let f = &n.groups[&x].following;
            let quiet = f.quiet_until.unwrap();
            waits.push(quiet.duration_since(Instant::now()).as_secs() + 1);
            assert_eq!(f.rounds, 3);
            // Another member able to answer comes during the wait: asked at once.
            let cy = PeerId::random();
            member(n, x, cy, DeviceIdentity::generate().unwrap().public_key());
            n.follow_move(x);
            let asked = n.groups[&x].following.asking.as_ref().map(|a| a.peer);
            assert_eq!(
                asked,
                Some(cy),
                "the member that came, not those asked in vain"
            );
            waits
        })
        .await;
        assert_eq!(waits, [60, 120, 240, 60]);
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// A move to a log no member has: after two rounds of asks in vain, not one, it is known to
    /// lead nowhere and the application is told, so that the group can be got out of it
    /// (audit 22-Dec, M1). Once the log comes after all, it is followed as any.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_to_a_log_nobody_has_is_known_to_lead_nowhere() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (bea_node, mut bea_events) = node(&bea, &log);
        let ana_peer = PeerId::random();
        let mut moved = log.clone();
        let new = moved.new_log_for_move(&ana, 10).unwrap();
        moved.move_to(&ana, &new, 11).unwrap();
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        let after = inspect(&bea_node, move |n| {
            let mut after = vec![n.groups[&x].leads_nowhere()];
            for _ in 0..2 {
                let slot = n.groups.get_mut(&x).unwrap();
                slot.following.quiet_until = None;
                slot.following.asking = None;
                slot.following.tried.insert(ana_peer);
                slot.following.in_vain = true;
                n.follow_move(x);
                after.push(n.groups[&x].leads_nowhere());
            }
            // Ana moved it herself: Bea, below, does not move it over her.
            assert!(!n.groups[&x].moves_over());
            after
        })
        .await;
        assert_eq!(after, [false, false, true]);
        assert_eq!(moved_told(&mut bea_events), (None, Some(x)));
        let answer = MemberResponse::MovedLog {
            entries: (new.entries_in_order().iter())
                .map(|e| e.encode().into())
                .collect(),
            more: None,
        };
        bea_takes(&bea_node, x, ana_peer, answer).await;
        assert!(runs(&bea_node, x, new.group_id()).await);
        assert!(!inspect(&bea_node, move |n| n.groups[&x].leads_nowhere()).await);
        bea_node.shutdown().await.unwrap();
    }

    /// One member of several says little of a move whose log others may have: asked again and
    /// again it takes half an hour of rounds; one that comes during a wait closes no round; and
    /// a second member that has nothing settles it, told once (audit 23-Dec, M1).
    #[tokio::test(flavor = "multi_thread")]
    async fn one_member_of_several_does_not_say_that_a_move_leads_nowhere() {
        let ana = Arc::new(DeviceIdentity::generate().unwrap());
        let ids: Vec<_> = (0..4)
            .map(|_| Arc::new(DeviceIdentity::generate().unwrap()))
            .collect();
        let mut log = GroupLog::create(&ana, "friends", 1).unwrap();
        for (i, id) in ids.iter().enumerate() {
            log.add(&ana, id.public_key(), "One", 2 + i as u64).unwrap();
        }
        log.raise_level(&ana, Level::Five, 10).unwrap();
        let x = log.group_id();
        let mut moved = log.clone();
        let new = moved.new_log_for_move(&ana, 11).unwrap();
        moved.move_to(&ana, &new, 12).unwrap();
        let bea = &ids[0];
        for second in [false, true] {
            let (bea_node, mut events) = node(bea, &log);
            let (carlos_peer, dan_peer) = (PeerId::random(), PeerId::random());
            let (carlos, dan) = (ids[1].public_key(), ids[2].public_key());
            bea_gets_the_move(&bea_node, x, carlos_peer, carlos, moved.clone()).await;
            let seen = inspect(&bea_node, move |n| {
                let refuses = |n: &mut Node, peer: PeerId| {
                    let asking = n.groups[&x].following.asking.as_ref().map(|a| a.peer);
                    assert_eq!(asking, Some(peer));
                    n.on_response(peer, Pending::MovedLog(x, 0), MemberResponse::Refused);
                    n.follow_move(x);
                };
                let state = |n: &Node| {
                    let slot = &n.groups[&x];
                    (slot.following.rounds, slot.leads_nowhere())
                };
                let mut seen = Vec::new();
                // Asked again first if a failed dial let the first ask go.
                let following = &mut n.groups.get_mut(&x).unwrap().following;
                following.asking = None;
                following.tried.clear();
                following.quiet_until = None;
                n.follow_move(x);
                refuses(n, carlos_peer);
                seen.push(state(n));
                if second {
                    // Dan comes during the wait: asked at once, and no round of his own.
                    member(n, x, dan_peer, dan);
                    n.follow_move(x);
                    refuses(n, dan_peer);
                    seen.push(state(n));
                    assert!(n.groups[&x].following.asking.is_none());
                }
                while seen.len() < 7 {
                    n.groups.get_mut(&x).unwrap().following.quiet_until = None;
                    n.follow_move(x);
                    // In whichever order the members are asked.
                    while let Some(peer) = (n.groups[&x].following.asking.as_ref()).map(|a| a.peer)
                    {
                        refuses(n, peer);
                    }
                    seen.push(state(n));
                }
                seen
            })
            .await;
            let expected = if second {
                [
                    (1, false),
                    (1, false),
                    (2, true),
                    (3, true),
                    (4, true),
                    (5, true),
                    (6, true),
                ]
            } else {
                [
                    (1, false),
                    (2, false),
                    (3, false),
                    (4, false),
                    (5, false),
                    (6, true),
                    (7, true),
                ]
            };
            assert_eq!(seen, expected);
            let mut told = 0;
            while let Ok(event) = events.try_recv() {
                told += usize::from(matches!(event, NodeEvent::MoveRefused { .. }));
            }
            assert_eq!(told, 1, "told once");
            bea_node.shutdown().await.unwrap();
        }
    }

    /// A new log that only lacks this device exists: a member above the one that moved the
    /// group, let in apart from the move, is never offered to move it over that log, however
    /// often it is asked for (audit 23-Dec, M1).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_log_that_lacks_this_device_is_not_moved_over() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let dan = Arc::new(DeviceIdentity::generate().unwrap());
        let mut moved = log.clone();
        let new = moved.new_log_for_move(&ana, 10).unwrap();
        moved.move_to(&ana, &new, 11).unwrap();
        // Bea lets Dan in without having seen the move.
        let mut beas = log.clone();
        beas.add(&bea, dan.public_key(), "Dan", 5).unwrap();
        moved.insert_all(beas.entries().cloned());
        let start: Vec<serde_bytes::ByteBuf> = (new.entries_in_order().iter())
            .map(|e| e.encode().into())
            .collect();
        let (dan_node, _) = node(&dan, &beas);
        let ana_peer = PeerId::random();
        bea_gets_the_move(&dan_node, x, ana_peer, ana.public_key(), moved).await;
        for round in 1..=2 {
            let answer = MemberResponse::MovedLog {
                entries: start.clone(),
                more: None,
            };
            bea_takes(&dan_node, x, ana_peer, answer).await;
            assert!(!runs(&dan_node, x, new.group_id()).await);
            let (rounds, exists) = inspect(&dan_node, move |n| {
                n.groups.get_mut(&x).unwrap().following.quiet_until = None;
                n.follow_move(x);
                let slot = &n.groups[&x];
                assert!(!slot.moves_over());
                (slot.following.rounds, slot.following.exists)
            })
            .await;
            assert_eq!((rounds, exists), (round, true));
        }
        dan_node.shutdown().await.unwrap();
    }

    /// A `Moved` naming another group that runs here, without the one that moved this one in
    /// it (a chat of Bea's with Carlos), keeps nobody in the old log: Bea asks for the log the
    /// move that applies names (audit 22-Dec, M3).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_naming_another_group_here_keeps_nobody_back() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let carlos = DeviceIdentity::generate().unwrap();
        let mut chat = GroupLog::create(&bea, "Bea and Carlos", 1).unwrap();
        chat.add(&bea, carlos.public_key(), "Carlos", 2).unwrap();
        let there = chat.group_id();
        let naming = |t: u64| {
            let mut copy = log.clone();
            let [setup] = chat.heads()[..] else {
                unreachable!()
            };
            let body = Moved { to: there, setup }.body();
            copy.append(&ana, body, t).unwrap()
        };
        // On a log where the true move is the one that applies.
        let (moved, to) = (0..1024)
            .find_map(|t| {
                let mut copy = log.clone();
                let new = copy.new_log_for_move(&ana, 1000 + t).unwrap();
                copy.move_to(&ana, &new, 1001 + t).unwrap();
                copy.insert(naming(3000 + t)).unwrap();
                let to = new.group_id();
                (copy.moved().unwrap().1.to == to).then_some((copy, to))
            })
            .expect("the true move never came first in 1024");
        let (bea_node, _) = node(&bea, &log);
        inspect(&bea_node, move |n| n.add_group(GroupSetup::Member(chat))).await;
        let ana_peer = PeerId::random();
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        // Asked for above (a failed dial may have let that ask go since).
        let stays = inspect(&bea_node, move |n| n.stays_where_it_went(x, to)).await;
        assert!(!stays);
        bea_node.shutdown().await.unwrap();
    }

    /// Judging a new log that failed (an internal error) leaves the group free to ask again,
    /// another member first; one that failed judging something else leaves the ask as it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn judging_that_failed_lets_the_member_ask_again() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, _) = node(&bea, &log);
        let ana_peer = PeerId::random();
        let moved = inspect(&ana_node, move |n| {
            n.move_group(x, keep()).unwrap();
            n.groups[&x].ctx.log().clone()
        })
        .await;
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        let (other, asked) = inspect(&bea_node, move |n| {
            let cy = PeerId::random();
            member(n, x, cy, DeviceIdentity::generate().unwrap().public_key());
            let slot = n.groups.get_mut(&x).unwrap();
            slot.following.asking = None;
            slot.following.tried.clear();
            slot.following.judging = true;
            let failed = |moved| super::super::judging::Judged {
                peer: ana_peer,
                group: x,
                verdict: super::super::judging::Verdict::Failed { moved },
            };
            n.on_judged(failed(false));
            n.follow_move(x);
            let other = n.groups[&x].following.judging && n.groups[&x].following.asking.is_none();
            n.on_judged(failed(true));
            assert!(n.groups[&x].following.tried.contains(&ana_peer));
            n.follow_move(x);
            let asked = n.groups[&x].following.asking.as_ref().map(|a| a.peer);
            (other, asked == Some(cy))
        })
        .await;
        assert!(
            other,
            "a failed job of another kind leaves the judging of the new log"
        );
        assert!(asked, "another member is asked");
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// A member that runs the new log another way (an invite to it accepted before its ask
    /// was answered) judges it as one a member sent, and tells core the group moved, once;
    /// once followed, the new log is never asked for again, even when it stops running (left,
    /// say). A log run another way that is not the group as it was is refused, as when sent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_log_run_another_way_is_judged_and_followed() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, mut bea_events) = node(&bea, &log);
        let ana_peer = PeerId::random();
        let (to, moved, new) = inspect(&ana_node, move |n| {
            let to = n.move_group(x, keep()).unwrap();
            (
                to,
                n.groups[&x].ctx.log().clone(),
                n.groups[&to].ctx.log().clone(),
            )
        })
        .await;
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        // Asking Ana still: the new log runs here, so she is not waited on.
        let asking = inspect(&bea_node, move |n| {
            n.add_group(GroupSetup::Member(new));
            n.follow_moves();
            n.groups[&x].following.asking.is_some()
        })
        .await;
        assert!(!asking);
        let mut told = 0;
        for _ in 0..200 {
            let followed = inspect(&bea_node, move |n| n.groups[&x].following.followed).await;
            if followed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Then the new log stops here (left, say), and what Ana sent before is judged the
        // group: it is neither run again nor told.
        let (asked, runs) = inspect(&bea_node, move |n| {
            let me = n.groups[&x].me;
            let setup = n.groups[&x].ctx.moved().unwrap().1.setup;
            let entries: Vec<Vec<u8>> = (n.groups[&to].ctx.log().start_for_move(&setup, &me))
                .iter()
                .map(|e| e.encode())
                .collect();
            let verdict = judge_start(n.groups[&x].ctx.log(), to, &entries);
            assert!(matches!(verdict, StartVerdict::Follows(_)));
            n.follow_moves();
            n.drop_group(to);
            n.start_judged(ana_peer, x, verdict);
            n.follow_moves();
            (
                n.groups[&x].following.asking.is_some(),
                n.groups.contains_key(&to),
            )
        })
        .await;
        assert!(!asked && !runs);
        while let Ok(event) = bea_events.try_recv() {
            if let NodeEvent::GroupMoved { from, log } = event {
                assert_eq!((from, log.group_id()), (x, to));
                told += 1;
            }
        }
        assert_eq!(told, 1);
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// A first member that moves the group to a log that is not the group as it was, which a
    /// member runs another way (an invite to it): refused all the same, and never told to
    /// core as the group's new log.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_log_run_another_way_that_is_not_the_group_is_refused() {
        let (ana, bea, mut log) = group();
        let x = log.group_id();
        let (bea_node, mut bea_events) = node(&bea, &log);
        let mut other = GroupLog::create(&ana, "not friends", 10).unwrap();
        other.raise_level(&ana, Level::CURRENT, 11).unwrap();
        other.add(&ana, bea.public_key(), "Bea", 12).unwrap();
        let [setup] = other.heads()[..] else {
            unreachable!()
        };
        let body = Moved {
            to: other.group_id(),
            setup,
        }
        .body();
        log.append(&ana, body, 13).unwrap();
        bea_gets_the_move(&bea_node, x, PeerId::random(), ana.public_key(), log).await;
        inspect(&bea_node, move |n| {
            n.groups.get_mut(&x).unwrap().following.asking = None;
            n.add_group(GroupSetup::Member(other));
            n.follow_moves();
        })
        .await;
        for _ in 0..200 {
            let refused =
                inspect(&bea_node, move |n| n.groups[&x].following.refused.is_some()).await;
            if refused {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (refused, followed) = inspect(&bea_node, move |n| {
            let f = &n.groups[&x].following;
            (f.refused.is_some(), f.followed)
        })
        .await;
        assert!(refused && !followed);
        assert_eq!(moved_told(&mut bea_events), (None, Some(x)));
        bea_node.shutdown().await.unwrap();
    }

    /// A member that runs the new log while it leaves it (left at a start not long ago, the
    /// leave not delivered yet): never follows the move into it again, once it stops.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_log_left_here_is_not_followed_again() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, mut bea_events) = node(&bea, &log);
        let ana_peer = PeerId::random();
        let (to, moved, mut new) = inspect(&ana_node, move |n| {
            let to = n.move_group(x, keep()).unwrap();
            (
                to,
                n.groups[&x].ctx.log().clone(),
                n.groups[&to].ctx.log().clone(),
            )
        })
        .await;
        new.append(&bea, fogata_state::Body::Leave, now_ms())
            .unwrap();
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        let (followed, asked, runs) = inspect(&bea_node, move |n| {
            n.add_group(GroupSetup::Member(new));
            n.follow_moves();
            let followed = n.groups[&x].following.followed;
            // The leave delivered: the new log stops here.
            n.drop_group(to);
            n.follow_moves();
            (
                followed,
                n.groups[&x].following.asking.is_some(),
                n.groups.contains_key(&to),
            )
        })
        .await;
        assert!(followed && !asked && !runs);
        assert_eq!(moved_told(&mut bea_events), (None, None));
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// A new log run another way that judges as no use here yet (a copy that lacks some of
    /// the move's setup): no member is counted as having failed, and it is judged again only
    /// once it changes, not at each heartbeat.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_log_run_here_of_no_use_yet_is_judged_once_per_change() {
        let (ana, bea, mut log) = group();
        // Limits of its own: written last in the new log's setup, after Bea is added.
        let limits = fogata_state::Body::SetLimits {
            members: 7,
            room: 5,
        };
        log.append(&ana, limits, 4).unwrap();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, _) = node(&bea, &log);
        let (moved, new) = inspect(&ana_node, move |n| {
            let to = n.move_group(x, keep()).unwrap();
            (
                n.groups[&x].ctx.log().clone(),
                n.groups[&to].ctx.log().clone(),
            )
        })
        .await;
        let to = new.group_id();
        // A copy of the new log that lets Bea in and lacks the last entry of the setup.
        let setup = moved.moved().unwrap().1.setup;
        let mut part = GroupLog::empty(to);
        part.insert_all(new.entries().filter(|e| e.hash() != setup).cloned());
        let entries: Vec<Vec<u8>> = (part.start_for_move(&setup, &bea.public_key()).iter())
            .map(|e| e.encode())
            .collect();
        assert!(part.state().is_member(&bea.public_key()));
        assert!(matches!(
            judge_start(&moved, to, &entries),
            StartVerdict::Unusable
        ));
        bea_gets_the_move(&bea_node, x, PeerId::random(), ana.public_key(), moved).await;
        inspect(&bea_node, move |n| {
            n.add_group(GroupSetup::Member(part));
            n.follow_moves();
        })
        .await;
        for _ in 0..200 {
            if !inspect(&bea_node, move |n| n.groups[&x].following.judging).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (tried, in_vain, followed, again) = inspect(&bea_node, move |n| {
            n.follow_moves();
            let f = &n.groups[&x].following;
            let me = n.local_peer();
            (f.tried.contains(&me), f.in_vain, f.followed, f.judging)
        })
        .await;
        assert_eq!(
            (tried, in_vain, followed, again),
            (false, false, false, false)
        );
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// A new log that waits for the person here (an invitation not answered): a member's
    /// start that is the group is not run and not asked for again; once the invitation is
    /// taken (the new log run another way), the move is followed and told once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_log_that_waits_for_the_person_is_followed_once_taken() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, mut bea_events) = node(&bea, &log);
        let (ana_peer, bea_peer) = (PeerId::random(), PeerId::random());
        let bea_key = bea.public_key();
        let (to, moved, new, answer) = inspect(&ana_node, move |n| {
            member(n, x, bea_peer, bea_key);
            let to = n.move_group(x, keep()).unwrap();
            let answer = n.on_request(
                bea_peer,
                MemberRequest::MovedLog {
                    group_id: x.as_bytes().to_vec(),
                    from: 0,
                },
            );
            (
                to,
                n.groups[&x].ctx.log().clone(),
                n.groups[&to].ctx.log().clone(),
                answer,
            )
        })
        .await;
        bea_node.set_waits_for_yes(Box::new(move |log| log.group_id() == to));
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        bea_takes(&bea_node, x, ana_peer, answer).await;
        assert!(!runs(&bea_node, x, to).await);
        let (waits, asked) = inspect(&bea_node, move |n| {
            n.follow_moves();
            let f = &n.groups[&x].following;
            (f.waits, f.asking.is_some())
        })
        .await;
        assert!(waits && !asked);
        assert_eq!(moved_told(&mut bea_events), (None, None));
        // Taken: run another way, and followed.
        inspect(&bea_node, move |n| {
            n.add_group(GroupSetup::Member(new));
            n.follow_moves();
        })
        .await;
        for _ in 0..200 {
            if inspect(&bea_node, move |n| n.groups[&x].following.followed).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(moved_told(&mut bea_events), (Some(to), None));
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// A move followed before core learned that its new log is an invitation here (one
    /// that came at the same time): held, the new log stops running and is not asked for
    /// again; taken, it is followed and told again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_held_for_an_invitation_is_followed_once_taken() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, mut bea_events) = node(&bea, &log);
        let (ana_peer, bea_peer) = (PeerId::random(), PeerId::random());
        let bea_key = bea.public_key();
        let (to, moved, new, answer) = inspect(&ana_node, move |n| {
            member(n, x, bea_peer, bea_key);
            let to = n.move_group(x, keep()).unwrap();
            let answer = n.on_request(
                bea_peer,
                MemberRequest::MovedLog {
                    group_id: x.as_bytes().to_vec(),
                    from: 0,
                },
            );
            (
                to,
                n.groups[&x].ctx.log().clone(),
                n.groups[&to].ctx.log().clone(),
                answer,
            )
        })
        .await;
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        bea_takes(&bea_node, x, ana_peer, answer).await;
        assert!(runs(&bea_node, x, to).await);
        assert_eq!(moved_told(&mut bea_events), (Some(to), None));
        bea_node.hold_move(x, to).await.unwrap();
        let (runs_now, asked) = inspect(&bea_node, move |n| {
            n.follow_moves();
            (
                n.groups.contains_key(&to),
                n.groups[&x].following.asking.is_some(),
            )
        })
        .await;
        assert!(!runs_now && !asked);
        inspect(&bea_node, move |n| {
            n.add_group(GroupSetup::Member(new));
            n.follow_moves();
        })
        .await;
        for _ in 0..200 {
            if inspect(&bea_node, move |n| n.groups[&x].following.followed).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(moved_told(&mut bea_events), (Some(to), None));
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }

    /// A hold that comes once the person took the new log (their yes before core's hold
    /// reached the node) holds nothing, and the move is told again; one for a log not taken
    /// whose old group no longer runs here drops it (that group waits for the person too).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hold_after_the_yes_holds_nothing() {
        let (ana, bea, log) = group();
        let x = log.group_id();
        let (ana_node, _) = node(&ana, &log);
        let (bea_node, mut bea_events) = node(&bea, &log);
        let (ana_peer, bea_peer) = (PeerId::random(), PeerId::random());
        let bea_key = bea.public_key();
        let (to, moved, answer) = inspect(&ana_node, move |n| {
            member(n, x, bea_peer, bea_key);
            let to = n.move_group(x, keep()).unwrap();
            let answer = n.on_request(
                bea_peer,
                MemberRequest::MovedLog {
                    group_id: x.as_bytes().to_vec(),
                    from: 0,
                },
            );
            (to, n.groups[&x].ctx.log().clone(), answer)
        })
        .await;
        bea_gets_the_move(&bea_node, x, ana_peer, ana.public_key(), moved).await;
        bea_takes(&bea_node, x, ana_peer, answer).await;
        assert!(runs(&bea_node, x, to).await);
        assert_eq!(moved_told(&mut bea_events), (Some(to), None));
        // Taken meanwhile, the old group waiting for the person (added again, say): kept,
        // and not told again, or it would be held again, and so on.
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let (taken, old_taken) = (
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
        );
        let (is_taken, is_old_taken) = (taken.clone(), old_taken.clone());
        bea_node.set_taken(Box::new(move |id| {
            (*id == to && is_taken.load(SeqCst)) || (*id == x && is_old_taken.load(SeqCst))
        }));
        bea_node.hold_move(x, to).await.unwrap();
        let (runs_now, followed) = inspect(&bea_node, move |n| {
            (n.groups.contains_key(&to), n.groups[&x].following.followed)
        })
        .await;
        assert!(runs_now && followed);
        assert_eq!(moved_told(&mut bea_events), (None, None));
        // The old group taken too: told again, so that the move is noted.
        old_taken.store(true, SeqCst);
        bea_node.hold_move(x, to).await.unwrap();
        assert!(inspect(&bea_node, move |n| n.groups.contains_key(&to)).await);
        assert_eq!(moved_told(&mut bea_events), (Some(to), None));
        // Not taken, and the old group no longer run: the new log goes.
        taken.store(false, SeqCst);
        bea_node.drop_group(x).await.unwrap();
        bea_node.hold_move(x, to).await.unwrap();
        assert!(!inspect(&bea_node, move |n| n.groups.contains_key(&to)).await);
        ana_node.shutdown().await.unwrap();
        bea_node.shutdown().await.unwrap();
    }
}
