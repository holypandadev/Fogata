//! What a log judged, to take the same entries again without judging them again.
//!
//! Judging a log whole costs as much as its entries were made to cost: 4096 entries each
//! signed on parents nobody else is signed on take seconds in a release build, and a member
//! may bring a group there a few entries at a time. A device reads its logs back at every
//! start; judging them again there would cost as much each time. So what it judged of a log
//! is kept with it ([`Verdicts`]): which of the entries read were refused and which still wait
//! for parents, and what the authors of the rotations and removals among them saw (`Seen`),
//! which judging them where they apply would otherwise work out again, a group for each. Read back with the same entries, by a version that judges as the one that
//! wrote it, the others are taken as judged, and none is judged again. With any other entries
//! (a log changed, cut short or written by another version), or another way of judging, the
//! verdicts count for nothing and the entries are judged as they come.
//!
//! The verdicts say what is kept: whoever may write them may make this device keep entries
//! their authors could not make. Their keeper seals them (see `fogata-core`'s store).

use std::collections::{BTreeMap, BTreeSet, HashSet};

use fogata_crypto::{
    GroupId,
    codec::{DecodeError, Reader, Writer},
};
use sha2::{Digest, Sha256};

use super::{GroupLog, Taken, Work, level_ahead_of};
use crate::{
    entry::Body,
    entry::Entry,
    entry::EntryHash,
    state::{Level, Seen},
};

/// How judging goes, apart from the levels: raised whenever what any level keeps of the same
/// entries changes, so that verdicts written before count for nothing. 2: level seven. 3:
/// level seven lets a manager move a full log, and knows the step down its new log starts
/// with. 4: what level seven no longer counts, only where its author saw the raise to seven.
/// 5: at level seven, one member's share of a log. 6: at level seven, a manager moves a log
/// that holds a member's share, not only a full one. 7: at level seven, what was signed off
/// the raise to seven counts in its author's share, and of moves made apart the one by the
/// member above applies. 8: at level seven, a move of each member goes past the ceiling, and
/// which applies is settled on the ladder the group has with none. 9: at level seven, what
/// a move is signed on applies with it though a flood puts it past the ceiling.
pub(crate) const JUDGING: u32 = 9;

/// What [`Verdicts`] start with, and their format.
/// The highest level a copy up to beta 14 judges at: a raise past it that such a copy
/// stored was one it refused ([`GroupLog::read_stored`]).
const BETA_14_HIGHEST: Level = Level::Six;

const MAGIC: &[u8; 8] = b"fgjudged";
/// 2: with what the authors of rotations and removals saw.
const FORMAT: u8 = 2;

/// What a log judged of the entries it was read from or written with
/// ([`GroupLog::verdicts`]), to read them back without judging them again
/// ([`GroupLog::read_judged`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdicts {
    /// The highest level the code that judged them knows, and how it judges apart from that.
    level: u32,
    judging: u32,
    group_id: GroupId,
    /// A digest of the hashes of the entries read, whatever their order.
    read: [u8; 32],
    /// Entries read that the log did not keep.
    refused: BTreeSet<EntryHash>,
    /// Entries read that the log kept without judging them: their parents never came.
    waiting: BTreeSet<EntryHash>,
    /// What the authors of the `Rotate` and `Remove` entries kept saw, of those it was
    /// worked out for (see [`GroupLog::rotation_needed`]).
    seen: BTreeMap<EntryHash, Seen>,
}

impl Verdicts {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.raw(MAGIC)
            .u8(FORMAT)
            .u32(self.level)
            .u32(self.judging)
            .group(&self.group_id)
            .raw(&self.read);
        for set in [&self.refused, &self.waiting] {
            w.u32(set.len() as u32);
            for hash in set {
                w.raw(hash);
            }
        }
        w.u32(self.seen.len() as u32);
        for (hash, seen) in &self.seen {
            w.raw(hash)
                .u8(u8::from(seen.needed) | u8::from(seen.for_all) << 1);
        }
        w.into_bytes()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(bytes);
        if r.take(MAGIC.len())? != MAGIC || r.u8()? != FORMAT {
            return Err(DecodeError);
        }
        let level = r.u32()?;
        let judging = r.u32()?;
        let group_id = r.group()?;
        let read = r.array()?;
        let mut set = || -> Result<BTreeSet<EntryHash>, DecodeError> {
            let n = r.count(32)?;
            (0..n).map(|_| r.array()).collect()
        };
        let refused = set()?;
        let waiting = set()?;
        let mut seen = BTreeMap::new();
        for _ in 0..r.count(33)? {
            let hash = r.array()?;
            let flags = r.u8()?;
            if flags > 3 {
                return Err(DecodeError);
            }
            let saw = Seen {
                needed: flags & 1 != 0,
                for_all: flags & 2 != 0,
                bound: false,
            };
            seen.insert(hash, saw);
        }
        r.finish()?;
        Ok(Self {
            level,
            judging,
            group_id,
            read,
            refused,
            waiting,
            seen,
        })
    }

    /// Whether these are verdicts on `read`, entries of `group_id`, judged as this code
    /// judges.
    fn on(&self, group_id: GroupId, read: &BTreeSet<EntryHash>) -> bool {
        self.level == Level::CURRENT.number()
            && self.judging == JUDGING
            && self.group_id == group_id
            && self.read == digest(group_id, read)
    }
}

/// A digest of the set of hashes `read`, of entries of `group_id`.
fn digest(group_id: GroupId, read: &BTreeSet<EntryHash>) -> [u8; 32] {
    let mut sha = Sha256::new();
    sha.update(MAGIC);
    sha.update(group_id.as_bytes());
    sha.update((read.len() as u64).to_be_bytes());
    for hash in read {
        sha.update(hash);
    }
    sha.finalize().into()
}

impl GroupLog {
    /// What this log judged of `read`, the hashes of the entries it was read from (all of its
    /// entries, for a log about to be written whole).
    pub fn verdicts(&self, read: impl IntoIterator<Item = EntryHash>) -> Verdicts {
        let read: BTreeSet<EntryHash> = read.into_iter().collect();
        Verdicts {
            level: Level::CURRENT.number(),
            judging: JUDGING,
            group_id: self.group_id,
            read: digest(self.group_id, &read),
            refused: read
                .iter()
                .filter(|h| !self.entries.contains_key(h))
                .copied()
                .collect(),
            waiting: read
                .iter()
                .filter(|h| self.unjudged.contains(*h))
                .copied()
                .collect(),
            seen: self
                .cache
                .judged
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|(h, _)| read.contains(*h) && self.entries.contains_key(h))
                .map(|(h, s)| (*h, *s))
                .collect(),
        }
    }

    /// The log of `group_id` made of `entries`, as [`Self::insert_all`] makes it from nothing.
    /// When `verdicts` are this code's on the very same entries, those it kept are taken
    /// without judging them, and with no signature checked again when `signed` (the verdicts
    /// came from where nobody else writes); those it refused are left out. Otherwise each is
    /// judged as it comes, and the verdicts on them are returned, to keep in their place.
    pub fn read_judged(
        group_id: GroupId,
        entries: Vec<Entry>,
        verdicts: Option<&Verdicts>,
        signed: bool,
    ) -> (Self, Option<Verdicts>) {
        let mut log = Self::empty(group_id);
        let read: BTreeSet<EntryHash> = entries.iter().map(Entry::hash).collect();
        let Some(verdicts) = verdicts.filter(|v| v.on(group_id, &read)) else {
            let log = Self::read_stored(group_id, entries);
            let verdicts = log.verdicts(read);
            return (log, Some(verdicts));
        };
        let judged = read
            .iter()
            .filter(|h| !verdicts.refused.contains(*h) && !verdicts.waiting.contains(*h))
            .copied()
            .collect();
        log.cache
            .judged
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(verdicts.seen.iter().map(|(h, s)| (*h, *s)));
        // A `Level` entry above this version's levels is judged again, though it was
        // refused: refused again, it is what tells the person to update
        // ([`GroupLog::level_ahead`]). One entry, judged once.
        let entries = entries
            .into_iter()
            .filter(|e| !verdicts.refused.contains(&e.hash()) || level_ahead_of(e).is_some());
        log.insert_batch(
            entries,
            Work {
                judged,
                signed,
                ..Work::unbounded()
            },
        );
        (log, None)
    }

    /// The log of `group_id` made of `entries` read back from where it was stored, with
    /// nothing to say this code judged them as they came: as [`Self::insert_all`] makes it,
    /// but for a `Level` entry to a level past beta 14's ([`BETA_14_HIGHEST`]) that no other
    /// entry read names as a parent and that raises the group above the level the others
    /// leave it at, to a level this version judges at. Such an entry may be the raise a copy
    /// up to beta 14 refused, as one past its levels, and stored after the entries to tell
    /// its person again (see [`Self::entries_to_store`]): read as a raise here, it would be
    /// one that copy never judged, written when its members could not follow it. It is left
    /// out, and the next time the log is written whole it is gone. Raises to beta 14's own
    /// levels are kept: that copy judged them, so one stored is one it took. A raise past
    /// them this code took is not lost by this: it comes again from the members that have
    /// it, or the manager raises the group again, and is judged then as it comes. One above
    /// every level this version judges at is kept, refused again, to tell the person (see
    /// [`Self::level_ahead`]).
    pub fn read_stored(group_id: GroupId, entries: Vec<Entry>) -> Self {
        let named: HashSet<EntryHash> = (entries.iter())
            .flat_map(|e| e.parents.iter().copied())
            .collect();
        let (raises, rest): (Vec<Entry>, Vec<Entry>) = entries.into_iter().partition(|e| {
            matches!(e.body, Body::Level { level }
                if Level::numbered(level).is_some_and(|l| l > BETA_14_HIGHEST))
                && !named.contains(&e.hash())
        });
        let mut log = Self::empty(group_id);
        log.insert_all(rest);
        let level = log.level();
        log.insert_all(raises.into_iter().filter(
            |e| matches!(e.body, Body::Level { level: n } if Level::numbered(n) <= Some(level)),
        ));
        log
    }

    /// Takes the entries of `from`, a log of the same group: those it judged and kept are
    /// taken without judging them again, nor checking their signatures (whatever a log holds
    /// was judged or is waiting to be, in this process). Judging depends on nothing but an
    /// entry and those before it, so they are kept here as there. The others (those waiting
    /// there for parents this log may have) are judged as a batch from another device is
    /// ([`Self::insert_some`]).
    pub fn insert_judged(&mut self, from: &GroupLog) -> Taken {
        let judged: HashSet<EntryHash> = from
            .entries
            .keys()
            .filter(|h| !from.unjudged.contains(*h))
            .copied()
            .collect();
        self.insert_batch(
            from.entries_in_order().into_iter().cloned(),
            Work {
                views: super::MAX_VIEWS_PER_BATCH,
                judged,
                signed: true,
                ..Work::unbounded()
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use fogata_crypto::DeviceIdentity;

    use super::*;
    use crate::entry::Body;

    /// What was judged of a log kept by 0.1.0-beta.9 (format 1, judged at level three, no
    /// record of what authors saw), as it wrote it, for `entries` of `group_id`: refused and
    /// waiting none.
    fn as_beta_nine_kept(group_id: GroupId, entries: &[Entry]) -> Vec<u8> {
        let read: BTreeSet<EntryHash> = entries.iter().map(Entry::hash).collect();
        let mut w = Writer::default();
        w.raw(MAGIC)
            .u8(1)
            .u32(3)
            .u32(JUDGING)
            .group(&group_id)
            .raw(&digest(group_id, &read))
            .u32(0)
            .u32(0);
        w.into_bytes()
    }

    /// A log kept by the version before, with what it judged of it in its own form, reads
    /// back whole: those verdicts count for nothing here (another form, another level), the
    /// entries are judged once as they come, and the verdicts this version keeps in their
    /// place are returned.
    #[test]
    fn what_the_version_before_judged_counts_for_nothing_and_the_log_reads_whole() {
        let ana = DeviceIdentity::generate().unwrap();
        let bea = DeviceIdentity::generate().unwrap();
        let mut log = GroupLog::create(&ana, "g", 1).unwrap();
        log.add(&ana, bea.public_key(), "bea", 2).unwrap();
        log.rotate(&ana, 3).unwrap();
        log.remove(&ana, bea.public_key(), 4).unwrap();
        log.append(&ana, Body::Rename { name: "h".into() }, 5)
            .unwrap();
        let group = log.group_id();
        let stored: Vec<Entry> = log.entries_in_order().into_iter().cloned().collect();
        let before = as_beta_nine_kept(group, &stored);
        assert!(Verdicts::decode(&before).is_err());
        let old = Verdicts::decode(&before).ok();
        let (back, anew) = GroupLog::read_judged(group, stored.clone(), old.as_ref(), true);
        assert_eq!(back.hashes_in_order(), log.hashes_in_order());
        assert_eq!(back.state().applied, log.state().applied);
        assert_eq!(back.state().name, "h");
        let anew = anew.expect("judged anew");
        // Kept now with what the rotation's and the removal's authors saw.
        assert_eq!(anew.seen.len(), 2);
        let (again, none) = GroupLog::read_judged(group, stored, Some(&anew), true);
        assert!(none.is_none());
        assert_eq!(again.state().applied, log.state().applied);
    }

    /// A raise to seven that a copy of beta 14 refused, as past its levels, and stored after
    /// the log's entries, named by no entry, is no raise when this version reads that log
    /// back: the group stays at six, as its members saw it. One this version took, read back
    /// with what it judged of the log, stays.
    #[test]
    fn a_raise_beta_14_stored_after_the_entries_is_no_raise_read_back() {
        let ana = DeviceIdentity::generate().unwrap();
        let bea = DeviceIdentity::generate().unwrap();
        let mut log = GroupLog::create(&ana, "g", 1).unwrap();
        log.add(&ana, bea.public_key(), "bea", 2).unwrap();
        log.raise_level(&ana, Level::Six, 3).unwrap();
        let group = log.group_id();
        let raise = Entry::sign(&ana, group, log.heads(), 4, Body::Level { level: 7 });
        // As beta 14 kept it: refused, told of, stored after the entries.
        crate::state::HIGHEST.with(|h| h.set(Level::Six));
        let mut beta_14 = log.clone();
        assert!(beta_14.insert(raise.clone()).is_err());
        assert_eq!(beta_14.level_ahead(), Some(7));
        crate::state::HIGHEST.with(|h| h.set(Level::CURRENT));
        let mut stored: Vec<Entry> = beta_14.entries_in_order().into_iter().cloned().collect();
        stored.push(raise.clone());
        let (back, anew) = GroupLog::read_judged(group, stored.clone(), None, true);
        assert_eq!(back.level(), Level::Six);
        assert!(back.get(&raise.hash()).is_none());
        assert_eq!(back.level_ahead(), None);
        assert_eq!(back.hashes_in_order(), log.hashes_in_order());
        // Read again with what was judged of it: the same.
        let (again, _) = GroupLog::read_judged(group, stored, anew.as_ref(), true);
        assert_eq!(again.level(), Level::Six);
        assert!(again.get(&raise.hash()).is_none());
        // Taken here as it came, and stored by this version with what it judged.
        let mut ours = log.clone();
        ours.insert(raise.clone()).unwrap();
        assert_eq!(ours.level(), Level::Seven);
        let stored: Vec<Entry> = ours.entries_to_store().into_iter().cloned().collect();
        let judged = ours.verdicts(ours.hashes_to_store());
        let (back, none) = GroupLog::read_judged(group, stored, Some(&judged), true);
        assert!(none.is_none());
        assert_eq!(back.level(), Level::Seven);
        // A raise named by a later entry is read as the entry it is.
        let later = ours.append(&bea, Body::Rename { name: "h".into() }, 5);
        assert!(later.is_ok());
        let stored: Vec<Entry> = ours.entries_to_store().into_iter().cloned().collect();
        let (back, _) = GroupLog::read_judged(group, stored, None, true);
        assert_eq!(back.level(), Level::Seven);
    }

    /// A raise to one of beta 14's own levels, the newest entry of a log read back with
    /// nothing judged of it (a folder not sealed, or verdicts of an earlier judging), is the
    /// raise it is: beta 14 judged it, so a copy stored it only having taken it.
    #[test]
    fn a_newest_raise_to_beta_14_s_levels_stays_read_back() {
        let ana = DeviceIdentity::generate().unwrap();
        let bea = DeviceIdentity::generate().unwrap();
        let mut log = GroupLog::create(&ana, "g", 1).unwrap();
        log.add(&ana, bea.public_key(), "bea", 2).unwrap();
        log.raise_level(&ana, Level::Five, 3).unwrap();
        log.raise_level(&ana, Level::Six, 4).unwrap();
        assert_eq!(log.level(), Level::Six);
        let stored: Vec<Entry> = log.entries_to_store().into_iter().cloned().collect();
        let (back, _) = GroupLog::read_judged(log.group_id(), stored.clone(), None, true);
        assert_eq!(back.level(), Level::Six);
        assert_eq!(back.hashes_in_order(), log.hashes_in_order());
        let read = GroupLog::read_stored(log.group_id(), stored);
        assert_eq!(read.level(), Level::Six);
    }
}
