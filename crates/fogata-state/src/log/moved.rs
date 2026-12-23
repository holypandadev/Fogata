//! Moving a group to a new log, from level five (see [`Moved`]): how full a log is, the new
//! log the first member writes for a move, and what a member checks of it before following.
//!
//! A log never loses an entry, and every release takes a group from a friend or a joining
//! device only up to a limit, so a log grown past it stays out of reach for good. Level five
//! holds a log under a ceiling ([`crate::budget`]); a full one starts small again on a new
//! log, which the first member writes with entries of the kinds every release knows: the
//! group as it is where the move is signed, with new keys and no history. From level seven
//! any manager may move a nearly full log; its new log ends its start with a [`StepDown`], a kind
//! level seven knows, that gives the ladder back.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use fogata_crypto::{DeviceIdentity, DevicePublicKey};

use super::{GroupLog, StateError, Work};
use crate::{
    entry::{Body, Entry, EntryHash, Moved, StepDown, VoiceRoomId},
    state::{GroupState, Level},
};

/// How full a log is: what its entries that count hold, all authors together, and the most
/// they may from level five (see [`crate::budget`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogFill {
    pub entries: u32,
    pub bytes: usize,
    pub max_entries: u32,
    pub max_bytes: usize,
}

impl LogFill {
    /// How much of the ceiling the log holds, from 0 to 1 (or past it, for a log that grew
    /// before its group was raised to level five): the larger of entries and bytes.
    pub fn share(&self) -> f64 {
        let entries = f64::from(self.entries) / f64::from(self.max_entries.max(1));
        let bytes = self.bytes as f64 / self.max_bytes.max(1) as f64;
        entries.max(bytes)
    }

    /// Whether the log holds three quarters of its ceiling or more: the first member is
    /// offered to move it then, before it is full.
    pub fn nearly_full(&self) -> bool {
        self.share() >= 0.75
    }

    /// Whether the log is full: nothing but removals and leaves, `Level` entries and a move
    /// still applies there from level five.
    pub fn full(&self) -> bool {
        self.share() >= 1.0
    }

    /// Whether the log is full for a move: less than the reserve left under its ceiling, so
    /// that nothing but removals, leaves, a raise and a move still goes in.
    pub fn full_for_move(&self) -> bool {
        let (total, ceiling) = self.rooms();
        crate::budget::full_for_move(total, ceiling)
    }

    /// Whether the log is nearly full for a move: full for a move, or holding as much as one
    /// member's share of its ceiling, three quarters of it, which a member writing alone
    /// fills. From level seven any manager may move it then, not only the first member (see
    /// [`crate::Level::Seven`]).
    pub fn nearly_full_for_move(&self) -> bool {
        let (total, ceiling) = self.rooms();
        crate::budget::nearly_full_for_move(total, ceiling)
    }

    /// What the log holds, and its ceiling.
    fn rooms(&self) -> (crate::budget::RunRoom, crate::budget::RunRoom) {
        (
            crate::budget::RunRoom {
                entries: self.entries,
                bytes: self.bytes,
            },
            crate::budget::RunRoom {
                entries: self.max_entries,
                bytes: self.max_bytes,
            },
        )
    }
}

/// Who entries written apart from a move take out of the group it saw, or bring in (see
/// [`GroupLog::apart_from_move`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApartFromMove {
    pub removed: Vec<DevicePublicKey>,
    pub added: Vec<AddedApart>,
    /// Who took each of `removed` out: the author of its `Remove`, or the member itself for
    /// a leave.
    pub removed_by: BTreeMap<DevicePublicKey, DevicePublicKey>,
}

/// A device that entries written apart from a move bring in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddedApart {
    pub member: DevicePublicKey,
    /// The name it was added, or joined, with.
    pub name: String,
    /// Who let it in: the author of its `Add`, or of the `Welcome` that let in its `Join`.
    pub by: DevicePublicKey,
}

/// Why a new log is not the group a move says it is.
pub const NOT_THE_SAME_GROUP: &str = "the new log is not the group as it was";

impl GroupLog {
    /// How full this log is (see [`LogFill`]).
    pub fn fill(&self) -> LogFill {
        let (total, ceiling) = self.full().budget.fill();
        LogFill {
            entries: total.entries,
            bytes: total.bytes,
            max_entries: ceiling.entries,
            max_bytes: ceiling.bytes,
        }
    }

    /// What each member's entries that the log keeps hold, most first: who filled it.
    pub fn writers(&self) -> Vec<(DevicePublicKey, u32, usize)> {
        let mut by: BTreeMap<DevicePublicKey, (u32, usize)> = BTreeMap::new();
        for (hash, entry) in self.entries.iter() {
            let had = by.entry(entry.author).or_default();
            had.0 += 1;
            had.1 += self.encoded_len(hash);
        }
        let mut out: Vec<_> = by.into_iter().map(|(k, (n, b))| (k, n, b)).collect();
        out.sort_by_key(|(k, n, b)| (std::cmp::Reverse(*b), std::cmp::Reverse(*n), *k));
        out
    }

    /// The move that applies here, and its entry: the group lives on in the log it names,
    /// and nothing applies here after it.
    pub fn moved(&self) -> Option<(EntryHash, Moved)> {
        self.settled().0.moved
    }

    /// Makes the ceiling of this log smaller, for tests of what happens at it.
    #[cfg(test)]
    pub(crate) fn set_ceiling(&mut self, entries: u32, bytes: usize) {
        self.ceiling = crate::budget::RunRoom { entries, bytes };
        self.work_out_again();
        self.cache
            .views
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// The log made of the entries of this one in `keep`, taken as this log judged them
    /// (`keep` holds every entry before each of its own, all judged): what a log of just
    /// those settles, room rules too.
    fn made_of(&self, keep: &BTreeSet<EntryHash>) -> GroupLog {
        let mut log = GroupLog::empty(self.group_id);
        log.run_room = self.run_room;
        log.ceiling = self.ceiling;
        log.cache
            .judged
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(
                self.cache
                    .judged
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .filter(|(h, _)| keep.contains(*h))
                    .map(|(h, s)| (*h, *s)),
            );
        let judged: HashSet<EntryHash> = keep.iter().copied().collect();
        let entries: Vec<Entry> = (self.entries_in_order().into_iter())
            .filter(|e| keep.contains(&e.hash()))
            .cloned()
            .collect();
        log.insert_batch(
            entries,
            Work {
                judged,
                signed: true,
                ..Work::unbounded()
            },
        );
        log
    }

    /// Whether this device may move this group now (see [`Moved`]): from level five, the
    /// first member; from level seven, any manager once the log is nearly full for a move
    /// ([`LogFill::nearly_full_for_move`]). Not once it moved.
    pub fn may_move(&self, me: &DevicePublicKey) -> bool {
        let state = self.state();
        let manager_may = || {
            state.log_level >= Level::Seven
                && state.is_manager(me)
                && self.full().budget.nearly_full_for_move()
        };
        state.log_level >= Level::Five
            && state.moved.is_none()
            && (state.ladder.first() == Some(me) || manager_may())
    }

    /// The new log the first member, or from level seven a manager of a nearly full log, writes to
    /// move this group (see [`Moved`]): a new group that starts as this one is where the move
    /// is signed (on [`Self::heads`]), with entries of the kinds every release knows (and,
    /// by a manager that is not first, a [`StepDown`], which level seven knows). Its author
    /// creates it, raises it to the level this log is ordered at (no higher: the members
    /// chose that level, and a copy that judges at it and no later one follows the move),
    /// sets who manages, the icon, picture
    /// and rooms, adds every other member in ladder order with its name (which gives each
    /// the new key), sets the limits, and writes again the room rules in force: who may
    /// enter each room, and the time outs not run out at `now_ms`; a manager that is not
    /// first then steps down below the member above it. Open invites do not move: managers
    /// make new ones. A manager left out of a room by its rules, or which a time out of a
    /// member above it would leave as it is no longer allowed to, cannot give that group
    /// back ([`NOT_THE_SAME_GROUP`]): another manager or the first member moves it then.
    pub fn new_log_for_move(
        &self,
        identity: &DeviceIdentity,
        now_ms: u64,
    ) -> Result<GroupLog, StateError> {
        self.new_log_on(identity, &self.heads(), now_ms)
    }

    /// Whether this device may move the group again over the move that applies, which this
    /// copy found to lead to no log a member follows (one that is not the group,
    /// [`NOT_THE_SAME_GROUP`], or that no member has): from level
    /// seven, a member above its author that could have moved the group where that one did.
    /// Nothing else applies after a move, so without this a manager would stop a nearly full
    /// group for good with a move to a log that is not it (audit 21-Dec, CS203).
    pub fn may_move_over(&self, me: &DevicePublicKey) -> bool {
        let Some((hash, _)) = self.moved() else {
            return false;
        };
        let was = self.group_on(&self.entries[&hash].parents);
        was.log_level >= Level::Seven
            && self.state().is_member(me)
            && was.is_manager(me)
            && match (was.rank(me), was.rank(&self.entries[&hash].author)) {
                (Some(mine), Some(theirs)) => mine < theirs,
                _ => false,
            }
    }

    /// What the move that applies was signed on, where this device moves over it
    /// ([`Self::may_move_over`]).
    fn over_moved(&self, me: &DevicePublicKey) -> Result<Vec<EntryHash>, StateError> {
        self.moved()
            .filter(|_| self.may_move_over(me))
            .map(|(hash, _)| self.entries[&hash].parents.clone())
            .ok_or(StateError::NotAllowed(crate::state::MOVED_AWAY))
    }

    /// [`Self::new_log_for_move`] over a move that leads nowhere ([`Self::may_move_over`]):
    /// the group as that move saw it.
    pub fn new_log_over_move(
        &self,
        identity: &DeviceIdentity,
        now_ms: u64,
    ) -> Result<GroupLog, StateError> {
        self.new_log_on(identity, &self.over_moved(&identity.public_key())?, now_ms)
    }

    /// [`Self::move_to`] over a move that leads nowhere, to the log
    /// [`Self::new_log_over_move`] wrote: the move of the member higher on the ladder is the
    /// one that applies.
    pub fn move_over(
        &mut self,
        identity: &DeviceIdentity,
        new: &GroupLog,
        now_ms: u64,
    ) -> Result<Entry, StateError> {
        let on = self.over_moved(&identity.public_key())?;
        self.move_on(identity, on, new, now_ms)
    }

    /// [`Self::new_log_for_move`] of the group as the entries `on` make it.
    fn new_log_on(
        &self,
        identity: &DeviceIdentity,
        on: &[EntryHash],
        now_ms: u64,
    ) -> Result<GroupLog, StateError> {
        let was = self.group_on(on);
        let me = identity.public_key();
        if was.log_level < Level::Five {
            return Err(StateError::NotAllowed("a group moves from level five"));
        }
        if was.moved.is_some() {
            return Err(StateError::NotAllowed(crate::state::MOVED_AWAY));
        }
        let first = was.ladder.first() == Some(&me);
        if !first && !self.may_move(&me) && !self.may_move_over(&me) {
            return Err(StateError::NotAllowed(crate::state::MOVED_NOT_FIRST));
        }
        let everyone = BTreeSet::new();
        let mut log = self.like(&was, identity, &was.name, &everyone, now_ms)?;
        if !first {
            let rank = was.rank(&me).expect("a manager is a member");
            let below = was.ladder[rank - 1];
            log.append(identity, StepDown { below }.body(), now_ms)?;
        }
        same_group(&was, &log.state(), now_ms, &me)
            .map_err(|_| StateError::NotAllowed(NOT_THE_SAME_GROUP))?;
        Ok(log)
    }

    /// Whether the people of this log are those of `old`, as one that goes on from it has
    /// ([`Self::new_log_to_continue`]): each was a member there, and none was taken out there.
    /// Who left it still counts. When they were taken out does not: this log says itself when
    /// it was made, and could be dated before (audit 23-Dec).
    pub fn is_of_the_people_of(&self, old: &GroupLog) -> bool {
        let there = old.state();
        let (mut came, mut out) = (HashSet::new(), HashSet::new());
        for entry in there.applied.iter().map(|hash| &old.entries[hash]) {
            match &entry.body {
                Body::Create { .. } | Body::Join { .. } => {
                    came.insert(entry.author);
                    out.remove(&entry.author);
                }
                Body::Add { member, .. } => {
                    came.insert(*member);
                    out.remove(member);
                }
                Body::Remove { member, .. } => {
                    out.insert(*member);
                }
                _ => {}
            }
        }
        (self.state().members.keys()).all(|m| came.contains(m) && !out.contains(m))
    }

    /// A new group with the people of this one but those in `without`, made by any member
    /// (`identity`), called `name`: for a group nobody manages any more, as when its only
    /// manager lost their device, or whose full log nobody may move. Unlike a move
    /// ([`Self::new_log_for_move`]) it takes nothing from this group, writes nothing in it
    /// and binds nobody: it is an invitation each member takes or not, and this group goes
    /// on for who stays. Its author is first in it, the others follow in ladder order, and
    /// as many of those that managed here and go on manage there. The rooms, who may enter
    /// each, the time outs in force, the icon, picture and limits are as here. Nobody left
    /// out gets its key. A group that moved is continued too, as it was where it did: whether
    /// the move leads anywhere, only who asked the members for the new log knows.
    pub fn new_log_to_continue(
        &self,
        identity: &DeviceIdentity,
        name: &str,
        without: &BTreeSet<DevicePublicKey>,
        now_ms: u64,
    ) -> Result<GroupLog, StateError> {
        let was = self.state();
        let me = identity.public_key();
        if !was.is_member(&me) || without.contains(&me) {
            return Err(StateError::NotAllowed("only a member continues a group"));
        }
        if !without.iter().any(|d| was.is_member(d)) {
            return Err(StateError::NotAllowed(
                "a group is continued without someone in it",
            ));
        }
        self.like(&was, identity, name, without, now_ms)
    }

    /// A new log by `identity` alone that starts as the group `was`, called `name`, without
    /// the members in `without`: its author first on the ladder, then the others in order.
    fn like(
        &self,
        was: &GroupState,
        identity: &DeviceIdentity,
        name: &str,
        without: &BTreeSet<DevicePublicKey>,
        now_ms: u64,
    ) -> Result<GroupLog, StateError> {
        let me = identity.public_key();
        let mut log = GroupLog::create(identity, name, now_ms)?;
        if was.log_level > log.level() {
            log.raise_level(identity, was.log_level, now_ms)?;
        }
        if let Some(first) = was.managers.first() {
            // As many as go on: with nobody left out, the same number.
            let gone = (was.ladder.iter().take(usize::from(first)))
                .filter(|d| without.contains(*d))
                .count();
            let comes_up = !was.is_manager(&me);
            let first = (usize::from(first) - gone.min(usize::from(first)) + usize::from(comes_up))
                .clamp(1, usize::from(u8::MAX)) as u8;
            log.append(identity, Body::SetManagers { first: Some(first) }, now_ms)?;
        }
        if was.icon != log.state().icon {
            log.append(identity, Body::SetIcon { icon: was.icon }, now_ms)?;
        }
        if let Some(picture) = &was.picture {
            let body = Body::SetPicture {
                picture: Some(picture.clone()),
            };
            log.append(identity, body, now_ms)?;
        }
        for room in &was.rooms {
            if !room.name.is_empty() || log.state().rooms.iter().all(|r| r.id != room.id) {
                let body = Body::SetRoom {
                    id: room.id,
                    name: room.name.clone(),
                };
                log.append(identity, body, now_ms)?;
            }
        }
        for device in (was.ladder.iter()).filter(|d| **d != me && !without.contains(*d)) {
            log.add(identity, *device, &was.members[device].name, now_ms)?;
        }
        if (was.max_members, was.max_in_room) != (log.state().max_members, log.state().max_in_room)
        {
            let limits = Body::SetLimits {
                members: was.max_members,
                room: was.max_in_room,
            };
            log.append(identity, limits, now_ms)?;
        }
        // A rule written by a member lower down lets in itself and those above it too: the
        // author, first here until it steps down, names them.
        for (room, only) in &was.rules.only {
            let mut members = only.clone();
            members.extend(was.rules.always_in.get(room).into_iter().flatten().copied());
            members.retain(|d| *d != me && !without.contains(d));
            log.set_room_access(identity, *room, Some(members.into_iter().collect()), now_ms)?;
        }
        for ((room, member), out) in &was.rules.kept_out {
            if out.until_ms.is_none_or(|until| now_ms < until)
                && was.is_member(member)
                && !without.contains(member)
                && (without.is_empty() || *member != me)
            {
                log.keep_out(identity, *room, *member, out.until_ms, now_ms)?;
            }
        }
        Ok(log)
    }

    /// Moves the group to `new`, the log [`Self::new_log_for_move`] wrote: writes the
    /// [`Moved`] naming it, signed on every entry here, so on the group `new` starts as.
    /// The first member only, at level five, or a manager of a nearly full log from level seven;
    /// nothing applies here after it.
    pub fn move_to(
        &mut self,
        identity: &DeviceIdentity,
        new: &GroupLog,
        now_ms: u64,
    ) -> Result<Entry, StateError> {
        self.move_on(identity, self.heads(), new, now_ms)
    }

    /// [`Self::move_to`], signed on `heads`.
    fn move_on(
        &mut self,
        identity: &DeviceIdentity,
        heads: Vec<EntryHash>,
        new: &GroupLog,
        now_ms: u64,
    ) -> Result<Entry, StateError> {
        let [setup] = new.heads()[..] else {
            return Err(StateError::NotAllowed("a new log starts with one head"));
        };
        let start = new.made_of(&new.before_and(&setup));
        let at = start.entries[&setup].time_ms;
        same_group(
            &self.group_on(&heads),
            &start.state(),
            at,
            &identity.public_key(),
        )
        .map_err(|_| StateError::NotAllowed(NOT_THE_SAME_GROUP))?;
        let body = Moved {
            to: new.group_id(),
            setup,
        }
        .body();
        self.append_on(identity, heads, body, now_ms)
    }

    /// Whether `new` is the group this one moved to: the log the move names, whose start
    /// (the entries before its `setup` and that one), written by the author of the move
    /// alone, gives the group as the move saw it (see [`same_group`]): what was written
    /// apart from the move changes nothing of it, wherever the order puts it, so a member
    /// that followed never has to go back. Time outs as at the start's last entry. Nothing
    /// but keys and history may differ: a member follows only to such a log.
    pub fn follows(&self, new: &GroupLog) -> Result<(), &'static str> {
        let (hash, moved) = self.moved().ok_or("the group did not move")?;
        self.follows_by(&hash, &moved, new)
    }

    /// Whether `new` is the group entry `hash` moved this one to, whether or not that move is
    /// the one that applies: a move its author could make, to a log that is this group as it
    /// saw it ([`Self::follows`]).
    pub fn leads_to(&self, hash: &EntryHash, new: &GroupLog) -> bool {
        (self.entries.get(hash))
            .and_then(|e| Moved::of(&e.body))
            .is_some_and(|moved| {
                !self.unjudged.contains(hash)
                    && self.moves(hash)
                    && self.follows_by(hash, &moved, new).is_ok()
            })
    }

    /// [`Self::follows`] for the move `moved`, entry `hash` here.
    fn follows_by(
        &self,
        hash: &EntryHash,
        moved: &Moved,
        new: &GroupLog,
    ) -> Result<(), &'static str> {
        if new.group_id() != moved.to {
            return Err("not the group the move names");
        }
        if !new.entries.contains_key(&moved.setup) || new.unjudged.contains(&moved.setup) {
            return Err("the new log lacks its start");
        }
        let start = new.made_of(&new.before_and(&moved.setup));
        let at = start.entries[&moved.setup].time_ms;
        let mover = self.entries[hash].author;
        if start.entries.values().any(|e| e.author != mover) {
            return Err(NOT_THE_SAME_GROUP);
        }
        same_group(
            &self.group_on(&self.entries[hash].parents),
            &start.state(),
            at,
            &mover,
        )
    }

    /// What member `follower` of the old group needs of this log to follow the move to it:
    /// entry `setup`, which the move names, and every entry before it (see
    /// [`Self::follows`]), by time then hash, so that parts of it asked for one after the
    /// other stay in place whatever this log takes meanwhile. A follower the start does not
    /// let in (added apart from the move, and added here again since, see
    /// [`Self::again_after_move`]) gets the rest of this log after it, by time then hash, so
    /// that it is a member of what it takes. Empty while this log lacks `setup` or has not
    /// judged it.
    pub fn start_for_move(&self, setup: &EntryHash, follower: &DevicePublicKey) -> Vec<&Entry> {
        if !self.entries.contains_key(setup) || self.unjudged.contains(setup) {
            return Vec::new();
        }
        let before = self.before_and(setup);
        let mut start: Vec<&Entry> = (before.iter())
            .filter_map(|h| self.entries.get(h))
            .collect();
        start.sort_by_key(|e| (e.time_ms, e.hash()));
        // The start is written by the author of the move alone, which adds every other
        // member.
        let let_in = start.iter().any(|e| {
            e.author == *follower
                || matches!(&e.body, Body::Add { member, .. } if member == follower)
        });
        if !let_in && self.state().is_member(follower) {
            let mut rest: Vec<&Entry> = (self.entries.values())
                .filter(|e| !before.contains(&e.hash()))
                .collect();
            rest.sort_by_key(|e| (e.time_ms, e.hash()));
            start.extend(rest);
        }
        start
    }

    /// What entries written apart from the move, kept and part of a run (so judged on what
    /// their authors saw), change of who is in the group the move saw: the new group starts
    /// as that group, and the author of the move writes these again there (nothing where the
    /// group did not move). Room rules and other changes written apart from a move are lost
    /// with the old log, as after any leave.
    pub fn apart_from_move(&self) -> ApartFromMove {
        let mut apart = ApartFromMove::default();
        let Some((hash, _)) = self.moved() else {
            return apart;
        };
        let saw = self.group_on(&self.entries[&hash].parents);
        let before = self.ancestors(&hash);
        let full = self.full();
        let mut removed = BTreeSet::new();
        let mut removed_by = BTreeMap::new();
        let mut added: BTreeMap<DevicePublicKey, (String, DevicePublicKey)> = BTreeMap::new();
        for h in &full.order.hashes {
            if *h == hash || before.contains(h) || full.budget.over.contains(h) {
                continue;
            }
            let entry = &self.entries[h];
            match &entry.body {
                Body::Remove { member, .. } if saw.is_member(member) => {
                    removed.insert(*member);
                    removed_by.entry(*member).or_insert(entry.author);
                }
                Body::Leave if saw.is_member(&entry.author) => {
                    removed.insert(entry.author);
                    removed_by.insert(entry.author, entry.author);
                }
                Body::Add { member, name, .. } if !saw.is_member(member) => {
                    added
                        .entry(*member)
                        .or_insert_with(|| (name.clone(), entry.author));
                }
                // A join lets its device in only with a manager's `Welcome` signed on it: that
                // manager let it in, with the name of the join.
                Body::Welcome { member, .. } if !saw.is_member(member) => {
                    if let Some(name) = self.joined_as(entry, member) {
                        added.entry(*member).or_insert_with(|| (name, entry.author));
                    }
                }
                _ => {}
            }
        }
        added.retain(|m, _| !removed.contains(m));
        apart.removed = removed.into_iter().collect();
        apart.removed_by = removed_by;
        apart.added = (added.into_iter())
            .map(|(member, (name, by))| AddedApart { member, name, by })
            .collect();
        apart
    }

    /// Writes again in this log, the one a group moved to from `old`, what entries written
    /// apart from the move changed of who is in it ([`Self::apart_from_move`]): removes the
    /// members they took out, and adds those they brought in whose adder they did not take
    /// out and is still a manager here. The author of the move writes them (the first
    /// member, or from level seven a manager), once each: a member already removed or gone
    /// from this log is not removed again, nor one added, removed or gone here added again,
    /// so what members decide here later stands. A removal of a member the author is not
    /// above (a manager that moved it, with a member above it taken out or gone) is written
    /// by the first member of this log, above every other, and by the member that wrote the
    /// removal, above it too, when it is a member here: else, with the first member away, the
    /// member would stay in and get its keys (audit 21-Dec, CS102). The leave of a member
    /// above the author is written by any member above the one that left, as the first may
    /// be away. An author gone from this log is above nobody (audit 21-Dec, CS207). A duplicate, when both write before they meet, is refused as any
    /// removal of a member already out. Returns the entries written; none where this device is neither, or
    /// the group did not move to this log.
    pub fn again_after_move(
        &mut self,
        identity: &DeviceIdentity,
        old: &GroupLog,
        now_ms: u64,
    ) -> Result<Vec<Entry>, StateError> {
        let mut written = Vec::new();
        self.again_after_move_into(identity, old, now_ms, &mut written)?;
        Ok(written)
    }

    /// Takes out of this log, that the group's move leads to, who went from `lost`, the log
    /// of another move this device followed before that one won: a move by a higher member may
    /// come weeks after the other was followed, and brings back, with this log's keys, who
    /// was taken out since (audit 22-Dec). Each device writes again the removals it wrote
    /// itself; for a member that left, the first member here or the one that made `lost` does. Only of
    /// members it is above here, and not of one this log took out before, so that what members decide
    /// here later stands. And each manager adds again who it brought into `lost` after its
    /// start and is there still: they never had `old`, the log both moves are of, and nobody
    /// runs `lost` any more (audit 23-Dec). Notes what it wrote in `written`, as
    /// [`Self::again_after_move_into`].
    pub fn again_after_lost_into(
        &mut self,
        identity: &DeviceIdentity,
        old: &GroupLog,
        lost: &GroupLog,
        now_ms: u64,
        written: &mut Vec<Entry>,
    ) -> Result<(), StateError> {
        let me = identity.public_key();
        let there = lost.state();
        let mut gone: BTreeMap<DevicePublicKey, DevicePublicKey> = BTreeMap::new();
        for hash in &there.applied {
            let entry = &lost.entries[hash];
            match &entry.body {
                Body::Remove { member, .. } => gone.insert(*member, entry.author),
                Body::Leave => gone.insert(entry.author, entry.author),
                _ => None,
            };
        }
        let out: BTreeSet<DevicePublicKey> = (self.entries.values())
            .filter_map(|entry| match &entry.body {
                Body::Remove { member, .. } => Some(*member),
                Body::Leave => Some(entry.author),
                _ => None,
            })
            .collect();
        for (member, by) in gone {
            let state = self.state();
            let writes = by == me
                || (by == member && (state.first() == Some(me) || there.creator == Some(me)));
            let above = (state.rank(&me)).is_some_and(|rank| Some(rank) < state.rank(&member));
            if writes
                && above
                && state.is_member(&member)
                && !there.is_member(&member)
                && !out.contains(&member)
            {
                written.push(self.remove(identity, member, now_ms)?);
            }
        }
        // Whom `lost` starts with: the group its move saw.
        let Some(start) = (old.entries.values())
            .find(|e| Moved::of(&e.body).is_some_and(|m| m.to == lost.group_id))
            .map(|e| old.group_on(&e.parents))
        else {
            return Ok(());
        };
        for (member, name) in lost.brought_in_by(&me, &there) {
            let state = self.state();
            if !start.is_member(&member)
                && there.is_member(&member)
                && !state.is_member(&member)
                && !out.contains(&member)
                && state.is_manager(&me)
                && state.members.len() < usize::from(state.max_members)
            {
                written.push(self.add(identity, member, &name, now_ms)?);
            }
        }
        Ok(())
    }

    /// Whom `by` let into this group, of which `state` is the state, with the name each came
    /// with: added, or let in with a [`Body::Welcome`] signed on their join.
    fn brought_in_by(
        &self,
        by: &DevicePublicKey,
        state: &GroupState,
    ) -> BTreeMap<DevicePublicKey, String> {
        let mut out = BTreeMap::new();
        for entry in state.applied.iter().map(|hash| &self.entries[hash]) {
            if entry.author != *by {
                continue;
            }
            match &entry.body {
                Body::Add { member, name, .. } => {
                    out.insert(*member, name.clone());
                }
                Body::Welcome { member, .. } => {
                    if let Some(name) = self.joined_as(entry, member) {
                        out.insert(*member, name);
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// The name `member` came with, in the join that `welcome` was signed on.
    fn joined_as(&self, welcome: &Entry, member: &DevicePublicKey) -> Option<String> {
        welcome.parents.iter().find_map(|p| {
            let join = self.entries.get(p).filter(|j| j.author == *member)?;
            match &join.body {
                Body::Join { name, .. } => Some(name.clone()),
                _ => None,
            }
        })
    }

    /// [`Self::again_after_move`], with what it wrote in `written` even when a later entry
    /// cannot be written: those are in this log already, and are to be sent.
    pub fn again_after_move_into(
        &mut self,
        identity: &DeviceIdentity,
        old: &GroupLog,
        now_ms: u64,
        written: &mut Vec<Entry>,
    ) -> Result<(), StateError> {
        let me = identity.public_key();
        let Some(mover) = (old.moved())
            .filter(|(_, m)| m.to == self.group_id)
            .map(|(h, _)| old.entries[&h].author)
        else {
            return Ok(());
        };
        let moved_by_me = mover == me;
        let first_here = !moved_by_me && self.state().first() == Some(me);
        let apart = old.apart_from_move();
        if !moved_by_me && apart.removed.is_empty() {
            return Ok(());
        }
        // Who this log already took out, let go or let in, by any entry it keeps.
        let (mut out, mut came) = (BTreeSet::new(), BTreeSet::new());
        for entry in self.entries.values() {
            match &entry.body {
                Body::Remove { member, .. } => {
                    out.insert(*member);
                }
                Body::Leave => {
                    out.insert(entry.author);
                }
                Body::Add { member, .. } => {
                    came.insert(*member);
                }
                Body::Join { .. } => {
                    came.insert(entry.author);
                }
                _ => {}
            }
        }
        for member in apart.removed.iter().copied() {
            let state = self.state();
            let above = |who: &DevicePublicKey| {
                (state.rank(who)).is_some_and(|rank| Some(rank) < state.rank(&member))
            };
            // Others write only what the author cannot.
            let by = apart.removed_by.get(&member);
            let left = by == Some(&member);
            // As for who was added: a removal by a device taken out itself, or no longer a
            // manager here, was signed on what it saw before, maybe long after it lost its
            // place (audit 21-Dec, CS202).
            let stands = left
                || by.is_some_and(|by| {
                    !apart.removed.contains(by) && !out.contains(by) && state.is_manager(by)
                });
            let writer = first_here || left || by == Some(&me);
            let mine = if moved_by_me {
                above(&me)
            } else {
                writer && above(&me) && !above(&mover)
            };
            if member != me && !out.contains(&member) && state.is_member(&member) && mine && stands
            {
                written.push(self.remove(identity, member, now_ms)?);
            }
        }
        if !moved_by_me {
            return Ok(());
        }
        for AddedApart { member, name, by } in apart.added {
            let state = self.state();
            let again = !apart.removed.contains(&by)
                && !out.contains(&member)
                && !came.contains(&member)
                && !state.is_member(&member)
                && state.is_manager(&by)
                && state.members.len() < usize::from(state.max_members);
            if again {
                written.push(self.add(identity, member, &name, now_ms)?);
            }
        }
        Ok(())
    }

    /// The group, room rules too, as the entries `parents` and every entry before them
    /// make it: what an entry signed on them saw.
    fn group_on(&self, parents: &[EntryHash]) -> GroupState {
        let mut keep = self.ancestors_of(parents);
        keep.extend(parents.iter().copied());
        self.made_of(&keep).state()
    }

    /// Entry `hash` and every entry before it.
    fn before_and(&self, hash: &EntryHash) -> BTreeSet<EntryHash> {
        let mut all = self.ancestors(hash);
        all.insert(*hash);
        all
    }
}

/// Whether `new` is the group `old` is, for a member: the same ladder, members and names
/// (`mover`'s may be blank: a new log starts with its `Create`, which names nobody), who
/// manages, name, icon, picture, limits, rooms and level, and who may enter each room at
/// `now_ms`, time outs and their ends included. Keys and history differ. The level may be
/// higher in `new`: this version moves a group at the level its log is ordered at, but
/// releases up to beta 14 raised the new log to their own latest level, and their moves
/// are followed still.
pub fn same_group(
    old: &GroupState,
    new: &GroupState,
    now_ms: u64,
    mover: &DevicePublicKey,
) -> Result<(), &'static str> {
    // A new log starts with a `Create`, which names its author nobody: the author of the
    // move, who writes it, keeps its name only where it had none (the one that made the
    // group).
    let first = Some(mover);
    let same_names = old.members.len() == new.members.len()
        && old.members.iter().all(|(key, member)| {
            new.members.get(key).is_some_and(|now| {
                now.name == member.name || (Some(key) == first && now.name.is_empty())
            })
        });
    let same = old.ladder == new.ladder
        && same_names
        && old.managers == new.managers
        && old.name == new.name
        && old.icon == new.icon
        && old.picture == new.picture
        && (old.max_members, old.max_in_room) == (new.max_members, new.max_in_room)
        && old.rooms == new.rooms
        && old.level <= new.level
        && entry_to_rooms(old, now_ms) == entry_to_rooms(new, now_ms);
    if same {
        Ok(())
    } else {
        Err(NOT_THE_SAME_GROUP)
    }
}

/// Who may enter each room at `now_ms`: for each room and member, whether the room is
/// one it may enter, and until when a time out in force keeps it out.
fn entry_to_rooms(
    state: &GroupState,
    now_ms: u64,
) -> Vec<(VoiceRoomId, DevicePublicKey, bool, Option<Option<u64>>)> {
    let mut out = Vec::new();
    for room in &state.rooms {
        let only = state.rules.only.get(&room.id);
        let always_in = state.rules.always_in.get(&room.id);
        for member in &state.ladder {
            let chosen = only.is_none_or(|o| o.contains(member))
                || always_in.is_some_and(|a| a.contains(member));
            let timed_out = (state.rules.kept_out.get(&(room.id, *member)))
                .filter(|k| k.until_ms.is_none_or(|until| now_ms < until))
                .map(|k| k.until_ms);
            out.push((room.id, *member, chosen, timed_out));
        }
    }
    out
}
