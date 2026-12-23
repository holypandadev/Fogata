//! Level seven: the boxes of a rotation go as far past the ceiling as a removal, only what
//! can count fills a log, and any manager moves a full one (see [`Level::Seven`]).

use super::*;
use crate::{
    budget::{CEILING, MOVES_IN_RESERVE, PAST_CEILING, PAST_SHARE},
    entry::{Changes, EpochLink, Moved, PqBoxes, PqKey, StepDown, payload_digest},
    state::{MOVED_NOT_FIRST, NOT_A_STEP_DOWN},
};

/// Ana's group (Bea managing too, Carlos a member) raised to `level` (six or seven), each
/// member's post-quantum key published.
fn with_keys(level: Level) -> (GroupLog, Device, Device, Device) {
    let (mut log, ana, bea, carlos) = two_managers();
    log.raise_level(&ana.id, Level::Five, 5).unwrap();
    log.raise_level(&ana.id, Level::Six, 6).unwrap();
    if level >= Level::Seven {
        log.raise_level(&ana.id, Level::Seven, 7).unwrap();
    }
    assert_eq!(log.level(), level);
    for (d, t) in [(&ana, 10), (&bea, 11), (&carlos, 12)] {
        log.publish_pq_key(&d.id, t).unwrap().unwrap();
    }
    (log, ana, bea, carlos)
}

/// The current epoch's secret as `device` reads it.
fn current_of(log: &GroupLog, device: &Device) -> Option<[u8; 32]> {
    let current = log.state().current_epoch()?.id;
    log.secrets(&device.id)
        .into_iter()
        .find(|(e, _)| *e == current)
        .map(|(_, s)| *s.as_bytes())
}

/// Bea signs `n` renames, each on the one before, the first on `parents`, into `log`.
fn flood_on(log: &mut GroupLog, bea: &Device, parents: Vec<EntryHash>, n: u64) {
    let mut parents = parents;
    for k in 0..n {
        let body = Body::Rename {
            name: format!("flood {k}"),
        };
        let entry = Entry::sign(&bea.id, log.group_id(), parents, 100 + k, body);
        parents = vec![entry.hash()];
        log.insert(entry).unwrap();
    }
}

/// The race of the audit: Ana removes Carlos (or rotates) where her log has room for the
/// rotation and its boxes, while Bea, who came in after her and whose entries the order
/// therefore puts first, fills the log to the ceiling on what she saw before. At six the
/// rotation applies and its boxes are past the ceiling: the members with a key are left
/// without the new epoch. At seven the boxes go as far past the ceiling as a removal, and
/// every member still in reads the epoch, on every copy.
#[test]
fn the_boxes_of_a_rotation_that_applies_always_fit() {
    for level in [Level::Six, Level::Seven] {
        for removal in [false, true] {
            let (mut log, ana, bea, carlos) = with_keys(level);
            let stale = log.heads();
            let fill = log.fill().entries;
            // Room for nine more entries: the flood, then the rotation, and nothing more.
            log.set_ceiling(fill + 10, CEILING.bytes);
            let rotation = if removal {
                log.remove(&ana.id, carlos.key(), 20).unwrap()
            } else {
                log.rotate(&ana.id, 20).unwrap()
            };
            let boxes = log.pq_boxes_of(&rotation.hash());
            assert_eq!(boxes.len(), 1, "written with its boxes: there was room");
            flood_on(&mut log, &bea, stale, 9);
            let mut copy = GroupLog::empty(log.group_id());
            copy.set_ceiling(fill + 10, CEILING.bytes);
            copy.insert_all(log.entries().cloned());
            for log in [&log, &copy] {
                let state = log.state();
                assert!(state.applied.contains(&rotation.hash()), "{level:?}");
                assert_eq!(state.current_epoch().unwrap().id, epoch_of(&rotation));
                if level >= Level::Seven {
                    assert!(state.applied.contains(&boxes[0]), "{level:?} {removal}");
                    let secret = current_of(log, &ana).unwrap();
                    assert_eq!(current_of(log, &bea), Some(secret));
                    assert!(!log.awaiting_pq_boxes(&bea.id));
                } else {
                    assert!(
                        state.rejected.contains(&(boxes[0], PAST_CEILING)),
                        "at six the boxes are past the ceiling"
                    );
                    assert_eq!(current_of(log, &bea), None);
                }
                if removal {
                    assert!(!state.is_member(&carlos.key()));
                    assert_eq!(current_of(log, &carlos), None);
                } else if level >= Level::Seven {
                    assert!(current_of(log, &carlos).is_some());
                }
            }
            assert_eq!(copy.ordered(), log.ordered());
            assert_eq!(copy.state().applied, log.state().applied);
        }
    }
}

/// The epoch a rotation starts.
fn epoch_of(entry: &Entry) -> EpochId {
    match &entry.body {
        Body::Rotate { rotation } | Body::Remove { rotation, .. } => rotation.epoch,
        _ => panic!("not a rotation"),
    }
}

/// Only the first boxes of a rotation, by its author and signed on it, go past the
/// ceiling: boxes written again, by someone else, or apart from the rotation count as
/// nothing at seven, and so fill nothing.
#[test]
fn only_the_boxes_of_a_rotation_go_past_the_ceiling() {
    let (mut log, ana, bea, _carlos) = with_keys(Level::Seven);
    let rotation = log.rotate(&ana.id, 20).unwrap();
    let boxes = log.pq_boxes_of(&rotation.hash());
    let body = log.get(&boxes[0]).unwrap().body.clone();
    let before = log.fill();
    let group = log.group_id();
    let again = Entry::sign(&ana.id, group, log.heads(), 21, body.clone());
    let by_bea = Entry::sign(&bea.id, group, log.heads(), 22, body.clone());
    // Apart from the rotation: signed on what came before it.
    let apart = Entry::sign(&ana.id, group, rotation.parents.clone(), 23, body);
    for entry in [again, by_bea, apart] {
        log.insert(entry.clone()).unwrap();
        assert!(!log.full().budget.live.contains(&entry.hash()));
    }
    assert_eq!(log.fill(), before, "they fill nothing");
    // Bea still reads the epoch from the boxes that count.
    assert_eq!(current_of(&log, &bea), current_of(&log, &ana));
}

/// A key that repeats its author's latest, and MLS Commits and Resyncs, which apply to
/// nothing, count at six and fill nothing at seven.
#[test]
fn only_what_can_count_fills_a_log_at_seven() {
    for level in [Level::Six, Level::Seven] {
        let (mut log, ana, bea, carlos) = with_keys(level);
        let group = log.group_id();
        let before = log.fill().entries;
        let repeated = Entry::sign(
            &bea.id,
            group,
            log.heads(),
            20,
            PqKey {
                key: bea.id.pq_public(),
            }
            .body(),
        );
        let link = EpochLink {
            epoch: 0,
            prev: None,
        };
        let commit = Entry::sign(
            &ana.id,
            group,
            log.heads(),
            21,
            Body::Commit {
                link,
                changes: Changes::new([carlos.key()], []),
                payload: payload_digest(b"c"),
                welcome: Some(payload_digest(b"w")),
            },
        );
        for entry in [repeated, commit.clone()] {
            log.insert(entry).unwrap();
        }
        // At seven the commit is part of no run, so no head: signed on it by hand.
        let mut parents = log.heads();
        parents.push(commit.hash());
        parents.sort_unstable();
        parents.dedup();
        let resync = Entry::sign(
            &carlos.id,
            group,
            parents,
            22,
            Body::Resync {
                link: EpochLink {
                    epoch: 1,
                    prev: Some(commit.hash()),
                },
                payload: payload_digest(b"r"),
            },
        );
        log.insert(resync).unwrap();
        let added = log.fill().entries - before;
        if level >= Level::Seven {
            assert_eq!(added, 0);
        } else {
            assert_eq!(added, 3);
        }
        // What every copy makes of them, whatever came first.
        let mut fresh = GroupLog::empty(group);
        fresh.insert_all(log.entries().cloned());
        assert_eq!(fresh.fill(), log.fill());
        assert_eq!(fresh.state().applied, log.state().applied);
    }
}

/// A key written again after another one came in its place (another install of the same
/// identity, then this one again) counts at seven: only a repeat of the latest is spare.
#[test]
fn a_key_written_back_counts_again() {
    let (mut log, _ana, bea, _carlos) = with_keys(Level::Seven);
    let group = log.group_id();
    let other = Device::new();
    for (key, t) in [(other.id.pq_public(), 20), (bea.id.pq_public(), 21)] {
        let before = log.fill().entries;
        let entry = Entry::sign(&bea.id, group, log.heads(), t, PqKey { key }.body());
        log.insert(entry).unwrap();
        assert_eq!(log.fill().entries, before + 1);
    }
    assert_eq!(log.state().pq_keys[&bea.key()], bea.id.pq_public());
    // The boxes kind is read as it always was.
    let rotation = log.rotate(&bea.id, 22).unwrap();
    let boxes = log.pq_boxes_of(&rotation.hash());
    assert!(PqBoxes::of(&log.get(&boxes[0]).unwrap().body).is_some());
}

/// [`with_keys`], and the log's ceiling set where it is full for a move: less than the
/// reserve left under it.
fn full(level: Level) -> (GroupLog, Device, Device, Device) {
    let (mut log, ana, bea, carlos) = with_keys(level);
    let fill = log.fill().entries;
    log.set_ceiling(fill + 10, CEILING.bytes);
    assert!(log.fill().full_for_move());
    (log, ana, bea, carlos)
}

/// At seven, a manager other than the first member moves a full log: its new log gives back
/// the group as it was, the first member on top (the step down at its start), and the
/// members follow it. Not before the log is full, not by a member that does not manage, and
/// not at six, where the first member alone still moves a log.
#[test]
fn a_manager_moves_a_full_log_at_seven() {
    // Not full yet: the first member alone.
    let (log, ana, bea, carlos) = with_keys(Level::Seven);
    assert!(log.may_move(&ana.key()) && !log.may_move(&bea.key()));
    assert_eq!(
        log.new_log_for_move(&bea.id, 30).err(),
        Some(StateError::NotAllowed(MOVED_NOT_FIRST))
    );
    // At six, full or not.
    let (mut six, _, bea6, _) = full(Level::Six);
    assert!(!six.may_move(&bea6.key()));
    let forged = Moved {
        to: GroupId::random().unwrap(),
        setup: [7; 32],
    };
    assert_eq!(
        six.append(&bea6.id, forged.body(), 30).err(),
        Some(StateError::NotAllowed(MOVED_NOT_FIRST))
    );
    drop((log, carlos));

    let (mut log, ana, bea, carlos) = full(Level::Seven);
    assert!(log.may_move(&ana.key()) && log.may_move(&bea.key()));
    // A member that does not manage cannot, even by hand.
    assert!(!log.may_move(&carlos.key()));
    assert_eq!(
        log.new_log_for_move(&carlos.id, 30).err(),
        Some(StateError::NotAllowed(MOVED_NOT_FIRST))
    );
    assert_eq!(
        log.append(&carlos.id, forged.body(), 30).err(),
        Some(StateError::NotAllowed(MOVED_NOT_FIRST))
    );
    let was = log.state();
    let new = log.new_log_for_move(&bea.id, 31).unwrap();
    let start = new.state();
    assert_eq!(start.ladder, was.ladder);
    assert_eq!(start.first(), Some(ana.key()));
    assert_eq!(start.managers, was.managers);
    assert_eq!(start.level, Level::CURRENT);
    assert!(start.is_member(&carlos.key()));
    let step = new.entries_in_order().into_iter().last().unwrap().clone();
    assert_eq!(StepDown::of(&step.body).map(|s| s.below), Some(ana.key()));
    assert_eq!(step.author, bea.key());
    let moved = log.move_to(&bea.id, &new, 32).unwrap();
    assert_eq!(log.moved().map(|(h, _)| h), Some(moved.hash()));
    log.follows(&new).unwrap();
    // Every copy takes it as a move, and each member gets the start it follows to.
    let mut copy = GroupLog::empty(log.group_id());
    copy.set_ceiling(log.fill().max_entries, CEILING.bytes);
    let mut all: Vec<Entry> = log.entries().cloned().collect();
    all.sort_by_key(Entry::hash);
    copy.insert_all(all);
    assert_eq!(copy.moved().map(|(h, _)| h), Some(moved.hash()));
    copy.follows(&new).unwrap();
    for member in [&ana, &carlos] {
        let mut theirs = GroupLog::empty(new.group_id());
        let setup = Moved::of(&moved.body).unwrap().setup;
        theirs.insert_all(
            new.start_for_move(&setup, &member.key())
                .into_iter()
                .cloned(),
        );
        copy.follows(&theirs).unwrap();
        assert!(theirs.state().is_member(&member.key()));
    }
}

/// Two managers move a full log at once, each on what it saw: every copy, given both in any
/// order, applies the same one, that of the member above, follows to its new log, and never
/// applies the other.
#[test]
fn two_managers_moving_at_once_end_with_the_same_move() {
    let (log, ana, bea, _) = full(Level::Seven);
    let (mut anas, mut beas) = (log.clone(), log.clone());
    let new_ana = anas.new_log_for_move(&ana.id, 40).unwrap();
    let by_ana = anas.move_to(&ana.id, &new_ana, 41).unwrap();
    let new_bea = beas.new_log_for_move(&bea.id, 40).unwrap();
    let by_bea = beas.move_to(&bea.id, &new_bea, 41).unwrap();
    anas.insert(by_bea.clone()).unwrap();
    beas.insert(by_ana.clone()).unwrap();
    let mut fresh = GroupLog::empty(log.group_id());
    fresh.set_ceiling(log.fill().max_entries, CEILING.bytes);
    let mut all: Vec<Entry> = anas.entries().cloned().collect();
    all.sort_by_key(Entry::hash);
    all.reverse();
    fresh.insert_all(all);
    let won = anas.moved().map(|(h, _)| h).unwrap();
    assert_eq!(won, by_ana.hash());
    let (winner, loser) = (&new_ana, &new_bea);
    for copy in [&anas, &beas, &fresh] {
        assert_eq!(copy.moved().map(|(h, _)| h), Some(won));
        assert_eq!(copy.state().applied, anas.state().applied);
        copy.follows(winner).unwrap();
        assert!(copy.follows(loser).is_err());
    }
}

/// A move signed long after another, on the entries the other was signed on, by a manager
/// that came in later (first in the common order) but stands below: it never takes the group
/// back from the log the members followed (audit 21-Dec, CS201). One by the first member
/// does stand over a manager's.
#[test]
fn a_late_move_by_a_member_below_does_not_take_the_group_back() {
    let (log, ana, bea, _) = full(Level::Seven);
    for (first, late, late_wins) in [(&ana, &bea, false), (&bea, &ana, true)] {
        let mut copy = log.clone();
        let new = copy.new_log_for_move(&first.id, 40).unwrap();
        let followed = copy.move_to(&first.id, &new, 41).unwrap();
        // Written on what the late one had before it, and given to a copy that moved.
        let mut stale = log.clone();
        let other = stale.new_log_for_move(&late.id, 90_000).unwrap();
        let moved = stale.move_to(&late.id, &other, 90_001).unwrap();
        copy.insert(moved.clone()).unwrap();
        let mut fresh = GroupLog::empty(log.group_id());
        fresh.set_ceiling(log.fill().max_entries, CEILING.bytes);
        fresh.insert_all(copy.entries().cloned().collect::<Vec<_>>());
        let expected = if late_wins { &moved } else { &followed };
        for at in [&copy, &fresh] {
            assert_eq!(at.moved().map(|(h, _)| h), Some(expected.hash()));
        }
        copy.follows(if late_wins { &other } else { &new }).unwrap();
    }
}

/// A step down applies only at the start of a log, by its first member: in a log where
/// others wrote it is refused, and at six it is a kind that level does not know.
#[test]
fn a_step_down_only_starts_a_log() {
    let (mut log, ana, bea, _) = with_keys(Level::Seven);
    let step = StepDown { below: bea.key() }.body();
    assert_eq!(
        log.append(&ana.id, step.clone(), 50).err(),
        Some(StateError::NotAllowed(NOT_A_STEP_DOWN))
    );
    // A log of Ana's alone at seven: Bea added, then Ana steps down below her.
    let mut own = GroupLog::create(&ana.id, "g", 1).unwrap();
    own.raise_level(&ana.id, Level::Seven, 2).unwrap();
    own.add(&ana.id, bea.key(), "bea", 3).unwrap();
    own.append(&ana.id, step.clone(), 4).unwrap();
    assert_eq!(own.state().ladder, vec![bea.key(), ana.key()]);
    // Bea above now: Ana cannot step down again.
    assert_eq!(
        own.append(&ana.id, StepDown { below: bea.key() }.body(), 5)
            .err(),
        Some(StateError::NotAllowed(NOT_A_STEP_DOWN))
    );
    // At six it changes nothing.
    let mut six = GroupLog::create(&ana.id, "g", 1).unwrap();
    six.raise_level(&ana.id, Level::Six, 2).unwrap();
    six.add(&ana.id, bea.key(), "bea", 3).unwrap();
    let _ = six.append(&ana.id, step, 4);
    assert_eq!(six.state().ladder, vec![ana.key(), bea.key()]);
}

/// What was written apart from a manager's move, kept and part of a run, is written again
/// in its new log by the manager that moved it: here a removal by the first member of a
/// member below the mover.
#[test]
fn the_manager_that_moved_writes_again_what_was_written_apart() {
    let (log, ana, bea, carlos) = full(Level::Seven);
    let mut anas = log.clone();
    let mut beas = log.clone();
    let mut new = beas.new_log_for_move(&bea.id, 60).unwrap();
    let moved = beas.move_to(&bea.id, &new, 61).unwrap();
    let removal = anas.remove(&ana.id, carlos.key(), 60).unwrap();
    beas.insert_all(anas.entries_in_order().into_iter().cloned());
    assert_eq!(beas.moved().map(|(h, _)| h), Some(moved.hash()));
    assert!(beas.apart_from_move().removed.contains(&carlos.key()));
    assert!(beas.get(&removal.hash()).is_some());
    // Ana, first in the new log, did not move it: she writes nothing.
    assert!(
        new.clone()
            .again_after_move(&ana.id, &beas, 62)
            .unwrap()
            .is_empty()
    );
    let written = new.again_after_move(&bea.id, &beas, 62).unwrap();
    assert_eq!(written.len(), 1);
    assert!(!new.state().is_member(&carlos.key()));
}

/// A removal written apart from a manager's move, of a member above that manager, is
/// written again in the new log by its first member, as the manager cannot: here Carlos,
/// third and managing too, moves the full log while Ana takes Bea out. Before, nobody wrote
/// it, and Bea stayed in the new log and got its keys.
#[test]
fn the_first_member_writes_again_a_removal_the_manager_that_moved_cannot() {
    let (mut log, ana, bea, carlos) = two_managers();
    log.append(&ana.id, Body::SetManagers { first: Some(3) }, 4)
        .unwrap();
    for (level, t) in [(Level::Five, 5), (Level::Six, 6), (Level::Seven, 7)] {
        log.raise_level(&ana.id, level, t).unwrap();
    }
    for (d, t) in [(&ana, 10), (&bea, 11), (&carlos, 12)] {
        log.publish_pq_key(&d.id, t).unwrap().unwrap();
    }
    let fill = log.fill().entries;
    log.set_ceiling(fill + 10, CEILING.bytes);
    assert!(log.may_move(&carlos.key()));
    let (mut anas, mut carloss) = (log.clone(), log.clone());
    let mut new = carloss.new_log_for_move(&carlos.id, 60).unwrap();
    let moved = carloss.move_to(&carlos.id, &new, 61).unwrap();
    anas.remove(&ana.id, bea.key(), 60).unwrap();
    carloss.insert_all(anas.entries_in_order().into_iter().cloned());
    assert_eq!(carloss.moved().map(|(h, _)| h), Some(moved.hash()));
    assert!(carloss.apart_from_move().removed.contains(&bea.key()));
    // Carlos, who moved it, is below Bea: he cannot take her out.
    assert!(
        new.clone()
            .again_after_move(&carlos.id, &carloss, 62)
            .unwrap()
            .is_empty()
    );
    assert!(new.state().is_member(&bea.key()));
    // Ana, first in the new log, does; once.
    let written = new.again_after_move(&ana.id, &carloss, 62).unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].author, ana.key());
    assert!(!new.state().is_member(&bea.key()));
    assert!(
        new.again_after_move(&ana.id, &carloss, 63)
            .unwrap()
            .is_empty()
    );
    // Bea herself, not first, writes nothing.
    assert!(
        new.again_after_move(&bea.id, &carloss, 64)
            .unwrap()
            .is_empty()
    );
}

/// A removal signed into the past by a manager that lost its place is not written again in
/// the new log: Bea, taken out by Ana, signs Carlos's removal on what she saw before, and Ana
/// moves the group. Before, the mover wrote it again as its own (audit 21-Dec, CS202).
#[test]
fn a_removal_by_one_that_lost_its_place_is_not_written_again() {
    let (log, ana, bea, carlos) = full(Level::Seven);
    let (mut anas, mut beas) = (log.clone(), log);
    anas.remove(&ana.id, bea.key(), 50).unwrap();
    let mut new = anas.new_log_for_move(&ana.id, 60).unwrap();
    anas.move_to(&ana.id, &new, 61).unwrap();
    beas.remove(&bea.id, carlos.key(), 40).unwrap();
    anas.insert_all(beas.entries_in_order().into_iter().cloned());
    assert!(anas.apart_from_move().removed.contains(&carlos.key()));
    assert!(new.again_after_move(&ana.id, &anas, 62).unwrap().is_empty());
    assert!(new.state().is_member(&carlos.key()));
}

/// A manager's move of a nearly full log to one that is not the group, by hand, does not stop
/// the group for good: a member above it moves it again from where that one did, every copy
/// applies that one, and the members follow it. Nobody else may (audit 21-Dec, CS203).
#[test]
fn a_member_above_moves_over_a_move_that_leads_nowhere() {
    let (mut log, ana, bea, carlos) = full(Level::Seven);
    let forged = Moved {
        to: GroupId::random().unwrap(),
        setup: [7; 32],
    };
    assert!(!log.may_move_over(&ana.key()), "nothing to move over");
    log.append(&bea.id, forged.body(), 30).unwrap();
    assert!(!log.may_move(&ana.key()));
    assert!(log.may_move_over(&ana.key()));
    for other in [&bea, &carlos] {
        assert!(!log.may_move_over(&other.key()));
        assert!(log.new_log_over_move(&other.id, 31).is_err());
    }
    let mut copy = log.clone();
    let new = log.new_log_over_move(&ana.id, 31).unwrap();
    let moved = log.move_over(&ana.id, &new, 32).unwrap();
    copy.insert(moved.clone()).unwrap();
    for at in [&log, &copy] {
        assert_eq!(at.moved().map(|(h, _)| h), Some(moved.hash()));
        at.follows(&new).unwrap();
        assert!(!at.may_move_over(&ana.key()));
    }
    assert!(new.state().is_member(&carlos.key()));
}

/// A raise to seven that settles what counts in no share is never spare: a copy that lacks it
/// is sent it, though it is past the ceiling. Before, copies that had it and copies that
/// synced later could differ in what is past a share (audit 21-Dec, CS204).
#[test]
fn a_raise_to_seven_past_the_ceiling_reaches_copies_that_sync_later() {
    let (mut log, ana, bea, _) = with_keys(Level::Six);
    let stale = log.heads();
    rename_by(&mut log, &bea, 30).unwrap();
    log.raise_level(&bea.id, Level::Seven, 40).unwrap();
    log.set_ceiling(log.fill().entries - 1, CEILING.bytes);
    let later = log.clone();
    // Ana's, apart from Bea's and on less: the order puts it second, past the ceiling.
    let raise = Entry::sign(
        &ana.id,
        log.group_id(),
        stale,
        41,
        Body::Level {
            level: Level::Seven.number(),
        },
    );
    log.insert(raise.clone()).unwrap();
    assert!(log.full().budget.over.contains(&raise.hash()));
    assert!(!log.spare().contains(&raise.hash()));
    assert!(log.hashes_to_send().contains(&raise.hash()));
    assert_ne!(log.needed_heads(), later.needed_heads());
}

/// A removal written apart from a manager's move, of a member above that manager, is
/// written again in the new log by the member that wrote it, when the first member is away:
/// here Yan, second, takes Xav out while Bea, fourth, moves the full log. Before, only Ana,
/// first, would have written it, and with Ana away Xav stayed in the new log and got its keys
/// (audit 21-Dec, CS102).
#[test]
fn the_remover_writes_again_a_removal_the_manager_that_moved_cannot() {
    let (ana, yan, xav, bea) = (Device::new(), Device::new(), Device::new(), Device::new());
    let mut log = GroupLog::create(&ana.id, "g", 1).unwrap();
    log.add(&ana.id, yan.key(), "yan", 2).unwrap();
    log.add(&ana.id, xav.key(), "xav", 3).unwrap();
    log.add(&ana.id, bea.key(), "bea", 4).unwrap();
    log.append(&ana.id, Body::SetManagers { first: Some(4) }, 5)
        .unwrap();
    for (level, t) in [(Level::Five, 6), (Level::Six, 7), (Level::Seven, 8)] {
        log.raise_level(&ana.id, level, t).unwrap();
    }
    for (d, t) in [(&ana, 10), (&yan, 11), (&xav, 12), (&bea, 13)] {
        log.publish_pq_key(&d.id, t).unwrap().unwrap();
    }
    let fill = log.fill().entries;
    log.set_ceiling(fill + 10, CEILING.bytes);
    assert!(log.may_move(&bea.key()));
    let (mut yans, mut beas) = (log.clone(), log.clone());
    let mut new = beas.new_log_for_move(&bea.id, 60).unwrap();
    let moved = beas.move_to(&bea.id, &new, 61).unwrap();
    yans.remove(&yan.id, xav.key(), 60).unwrap();
    beas.insert_all(yans.entries_in_order().into_iter().cloned());
    assert_eq!(beas.moved().map(|(h, _)| h), Some(moved.hash()));
    assert!(beas.apart_from_move().removed.contains(&xav.key()));
    // Bea, who moved it, is below Xav; Xav, removed, writes nothing either.
    for who in [&bea, &xav] {
        assert!(
            new.clone()
                .again_after_move(&who.id, &beas, 62)
                .unwrap()
                .is_empty()
        );
    }
    assert!(new.state().is_member(&xav.key()));
    // Yan, who took Xav out, does; once.
    let written = new.again_after_move(&yan.id, &beas, 62).unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].author, yan.key());
    assert!(!new.state().is_member(&xav.key()));
    assert!(new.again_after_move(&yan.id, &beas, 63).unwrap().is_empty());
    // Ana, back, finds it written: nothing more.
    assert!(new.again_after_move(&ana.id, &beas, 64).unwrap().is_empty());
}

/// The leave of a member above the one that moved the group is written again by any member
/// above the one that left, not by the first alone, which may be away; and a removal is by
/// the first when the one that moved the group is itself out of the new log by then: gone,
/// it is above nobody. Before, nobody wrote either (audit 21-Dec, CS207).
#[test]
fn what_the_one_that_moved_cannot_write_those_above_do() {
    let (ana, yan, xav, bea) = (Device::new(), Device::new(), Device::new(), Device::new());
    let mut log = GroupLog::create(&ana.id, "g", 1).unwrap();
    for (d, name, t) in [(&yan, "yan", 2), (&xav, "xav", 3), (&bea, "bea", 4)] {
        log.add(&ana.id, d.key(), name, t).unwrap();
    }
    log.append(&ana.id, Body::SetManagers { first: Some(4) }, 5)
        .unwrap();
    for (level, t) in [(Level::Five, 6), (Level::Six, 7), (Level::Seven, 8)] {
        log.raise_level(&ana.id, level, t).unwrap();
    }
    for (d, t) in [(&ana, 10), (&yan, 11), (&xav, 12), (&bea, 13)] {
        log.publish_pq_key(&d.id, t).unwrap().unwrap();
    }
    let fill = log.fill().entries;
    log.set_ceiling(fill + 10, CEILING.bytes);
    let mut beas = log.clone();
    let new = beas.new_log_for_move(&bea.id, 60).unwrap();
    beas.move_to(&bea.id, &new, 61).unwrap();

    // Xav leaves apart from the move. Bea is below him; Yan, above, writes it with Ana, first,
    // away, and Ana finds it written.
    let mut left = beas.clone();
    let mut xavs = log.clone();
    xavs.append(&xav.id, Body::Leave, 60).unwrap();
    left.insert_all(xavs.entries_in_order().into_iter().cloned());
    assert!(left.apart_from_move().removed.contains(&xav.key()));
    let mut at = new.clone();
    assert!(at.again_after_move(&bea.id, &left, 62).unwrap().is_empty());
    let written = at.again_after_move(&yan.id, &left, 62).unwrap();
    assert_eq!(written.len(), 1);
    assert!(!at.state().is_member(&xav.key()));
    assert!(at.again_after_move(&ana.id, &left, 63).unwrap().is_empty());

    // Xav is taken out apart from the move, and Bea, who moved it, is out of the new log.
    let mut taken = beas.clone();
    let mut anas = log.clone();
    anas.remove(&ana.id, xav.key(), 60).unwrap();
    taken.insert_all(anas.entries_in_order().into_iter().cloned());
    let mut at = new.clone();
    at.remove(&ana.id, bea.key(), 62).unwrap();
    let written = at.again_after_move(&ana.id, &taken, 63).unwrap();
    assert_eq!(written.len(), 1);
    assert!(!at.state().is_member(&xav.key()));
}

/// A rotation's hybrid boxes are signed on the rotation itself, however many heads the log
/// has: at seven, boxes not signed on their rotation count for nothing, and members that
/// sync later could not read the epoch. Here 200 changes side by side leave more heads than
/// an entry names.
#[test]
fn the_boxes_of_a_rotation_name_it_among_many_heads() {
    let (mut log, ana, bea, carlos) = with_keys(Level::Seven);
    let base = log.heads();
    let sides: Vec<Entry> = (0..200)
        .map(|i| {
            let body = Body::Rename {
                name: format!("side {i}"),
            };
            Entry::sign(&bea.id, log.group_id(), base.clone(), 1000 + i, body)
        })
        .collect();
    log.insert_all(sides);
    assert_eq!(log.heads().len(), MAX_PARENTS);
    let removal = log.remove(&ana.id, carlos.key(), 2000).unwrap();
    let boxes = log.pq_boxes_of(&removal.hash());
    assert_eq!(boxes.len(), 1, "the removal's boxes count");
    let entry = log.get(&boxes[0]).unwrap();
    assert!(entry.parents.contains(&removal.hash()));
    assert!(entry.parents.len() <= MAX_PARENTS);
}

/// A member that fills the log to its ceiling does not make its own removal fall back to a
/// rotation sealed with X25519 alone at seven: the removal and its hybrid boxes fit in the
/// slack past the ceiling, as both go there. At six the removal is written classic.
#[test]
fn a_removal_in_a_full_log_keeps_its_hybrid_boxes_at_seven() {
    for level in [Level::Six, Level::Seven] {
        let (mut log, ana, bea, carlos) = with_keys(level);
        let fill = log.fill().entries;
        log.set_ceiling(fill, CEILING.bytes);
        assert_eq!(
            rename_by(&mut log, &carlos, 70).err(),
            Some(StateError::NotAllowed(PAST_CEILING))
        );
        let removal = log.remove(&ana.id, carlos.key(), 71).unwrap();
        let state = log.state();
        assert!(state.applied.contains(&removal.hash()), "{level:?}");
        assert!(!state.is_member(&carlos.key()));
        let boxes = log.pq_boxes_of(&removal.hash());
        if level >= Level::Seven {
            assert_eq!(boxes.len(), 1, "hybrid");
            assert!(state.applied.contains(&boxes[0]));
            assert_eq!(current_of(&log, &bea), current_of(&log, &ana));
            assert!(current_of(&log, &bea).is_some());
        } else {
            assert!(boxes.is_empty(), "classic at six");
        }
    }
}

fn rename_by(log: &mut GroupLog, who: &Device, t: u64) -> Result<Entry, StateError> {
    log.append(
        &who.id,
        Body::Rename {
            name: format!("r{t}"),
        },
        t,
    )
}

/// What level seven counts as nothing (a key that repeats its author's latest, boxes written
/// again, MLS Commits and Resyncs) counts as it did where it was written before the raise
/// to seven: the raise changes nothing of what was kept and applied before it, on any copy.
/// After it, the same count as nothing.
#[test]
fn what_was_written_before_the_raise_to_seven_counts_as_at_six() {
    let (mut log, ana, bea, carlos) = with_keys(Level::Six);
    let group = log.group_id();
    let rotation = log.rotate(&ana.id, 20).unwrap();
    let boxes = log.pq_boxes_of(&rotation.hash());
    let boxes = log.get(&boxes[0]).unwrap().body.clone();
    let repeated = PqKey {
        key: bea.id.pq_public(),
    }
    .body();
    let commit = Body::Commit {
        link: EpochLink {
            epoch: 0,
            prev: None,
        },
        changes: Changes::new([carlos.key()], []),
        payload: payload_digest(b"c"),
        welcome: Some(payload_digest(b"w")),
    };
    // Each on the one before, so that every later entry is signed on them.
    let write = |log: &mut GroupLog, mls: Body, t: u64| -> Vec<EntryHash> {
        let mut written = Vec::new();
        for (who, body) in [(&bea, repeated.clone()), (&ana, boxes.clone()), (&ana, mls)] {
            let entry = Entry::sign(&who.id, group, log.heads(), t, body);
            written.push(entry.hash());
            log.insert(entry).unwrap();
        }
        written
    };
    let at_six = write(&mut log, commit, 30);
    let live = |log: &GroupLog, hashes: &[EntryHash]| -> Vec<bool> {
        let budget = &log.full().budget;
        hashes.iter().map(|h| budget.live.contains(h)).collect()
    };
    assert_eq!(live(&log, &at_six), [true; 3]);
    let before = log.fill();
    let applied = log.state().applied.clone();
    log.raise_level(&ana.id, Level::Seven, 40).unwrap();
    assert_eq!(log.level(), Level::Seven);
    assert_eq!(live(&log, &at_six), [true; 3]);
    assert_eq!(log.fill().entries, before.entries + 1);
    assert!(applied.iter().all(|h| log.state().applied.contains(h)));
    // After the raise, the same count as nothing.
    let resync = Body::Resync {
        link: EpochLink {
            epoch: 1,
            prev: Some(at_six[2]),
        },
        payload: payload_digest(b"r"),
    };
    let at_seven = write(&mut log, resync, 50);
    assert_eq!(live(&log, &at_seven), [false; 3]);
    assert_eq!(log.fill().entries, before.entries + 1);
    // What every copy makes of them, whatever came first.
    let mut fresh = GroupLog::empty(group);
    fresh.insert_all(log.entries().cloned());
    assert_eq!(fresh.fill(), log.fill());
    assert_eq!(fresh.state().applied, log.state().applied);
}

/// At seven, one member alone no longer fills a log: what Bea writes after the raise stops
/// at her share, three quarters of the ceiling, and Ana still writes in what is left, up to
/// the ceiling; a removal still goes past both. At six, Bea alone fills the log. Every copy
/// keeps and applies the same.
#[test]
fn one_member_alone_fills_no_more_than_its_share_at_seven() {
    for level in [Level::Six, Level::Seven] {
        let (mut log, ana, bea, carlos) = with_keys(level);
        let ceiling = log.fill().entries + 100;
        log.set_ceiling(ceiling, CEILING.bytes);
        let mut bea_wrote = 0;
        let why = loop {
            match rename_by(&mut log, &bea, 1_000 + bea_wrote) {
                Ok(_) => bea_wrote += 1,
                Err(StateError::NotAllowed(why)) => break why,
                Err(e) => panic!("{e:?}"),
            }
        };
        let fill = log.fill();
        if level >= Level::Seven {
            assert_eq!(why, PAST_SHARE);
            // Her post-quantum key, published after the raise, is in her share too.
            assert_eq!(bea_wrote + 1, u64::from(ceiling / 4 * 3));
            assert!(!fill.full(), "{fill:?}");
            let mut ana_wrote = 0;
            let why = loop {
                match rename_by(&mut log, &ana, 5_000 + ana_wrote) {
                    Ok(_) => ana_wrote += 1,
                    Err(StateError::NotAllowed(why)) => break why,
                    Err(e) => panic!("{e:?}"),
                }
            };
            assert_eq!(why, PAST_CEILING);
            assert!(ana_wrote > 0);
        } else {
            assert_eq!(why, PAST_CEILING);
        }
        assert_eq!(log.fill().entries, ceiling, "{level:?}");
        // A removal goes past both.
        log.remove(&bea.id, carlos.key(), 9_000).unwrap();
        assert!(!log.state().is_member(&carlos.key()));
        // Every copy, whatever came first.
        let mut fresh = GroupLog::empty(log.group_id());
        fresh.set_ceiling(ceiling, CEILING.bytes);
        let mut all: Vec<Entry> = log.entries().cloned().collect();
        all.sort_by_key(Entry::hash);
        fresh.insert_all(all);
        assert_eq!(fresh.fill(), log.fill());
        assert_eq!(fresh.state().applied, log.state().applied);
    }
}

/// At seven, a manager that is not first, writing alone while the first member is away,
/// fills its share and then moves the log, which holds a share but is not full: before, it
/// could neither fill the log nor move it. Whether its share runs out by entries (renames)
/// or by bytes (keys written back and forth, under a ceiling of few bytes). Not while the
/// log holds less than a share, and not at six, where it fills the log and only the first
/// member moves it.
#[test]
fn a_manager_writing_alone_fills_its_share_and_moves_the_log() {
    for by_bytes in [false, true] {
        for level in [Level::Six, Level::Seven] {
            let (mut log, ana, bea, carlos) = with_keys(level);
            let fill = log.fill();
            let (ceiling_entries, ceiling_bytes) = if by_bytes {
                (CEILING.entries, fill.bytes + (400 << 10))
            } else {
                (fill.entries + 400, CEILING.bytes)
            };
            log.set_ceiling(ceiling_entries, ceiling_bytes);
            let other = Device::new();
            let keys = [other.id.pq_public(), bea.id.pq_public()];
            let forged = Moved {
                to: GroupId::random().unwrap(),
                setup: [7; 32],
            };
            let mut t = 1_000;
            let why = loop {
                let fill = log.fill();
                // At seven, a manager may move the log once it holds a share, and not before.
                assert_eq!(
                    log.may_move(&bea.key()),
                    level >= Level::Seven && fill.nearly_full_for_move(),
                    "{level:?} {fill:?}"
                );
                if !log.may_move(&bea.key()) && t % 64 == 0 {
                    assert_eq!(
                        log.clone().append(&bea.id, forged.body(), t).err(),
                        Some(StateError::NotAllowed(MOVED_NOT_FIRST)),
                        "{level:?} {fill:?}"
                    );
                }
                // At six there is no share: Bea writes until the log holds three quarters.
                if level < Level::Seven && fill.nearly_full() {
                    break None;
                }
                t += 1;
                let written = if by_bytes {
                    let key = keys[usize::from(t % 2 == 0)].clone();
                    let entry = Entry::sign(
                        &bea.id,
                        log.group_id(),
                        log.heads(),
                        t,
                        PqKey { key }.body(),
                    );
                    log.insert(entry).map(drop)
                } else {
                    rename_by(&mut log, &bea, t).map(drop)
                };
                match written {
                    Ok(()) => {}
                    Err(StateError::NotAllowed(why)) => break Some(why),
                    Err(e) => panic!("{e:?}"),
                }
            };
            let fill = log.fill();
            assert!(
                fill.nearly_full_for_move() && !fill.full_for_move(),
                "{fill:?}"
            );
            if level < Level::Seven {
                assert_eq!(why, None);
                // At six only the first member moves it, full or not.
                assert!(!log.may_move(&bea.key()) && log.may_move(&ana.key()));
                continue;
            }
            assert_eq!(why, Some(PAST_SHARE));
            assert!(log.may_move(&bea.key()) && log.may_move(&ana.key()));
            assert!(!log.may_move(&carlos.key()));
            let new = log.new_log_for_move(&bea.id, t + 1).unwrap();
            let moved = log.move_to(&bea.id, &new, t + 2).unwrap();
            assert_eq!(log.moved().map(|(h, _)| h), Some(moved.hash()));
            // Every copy takes it as a move: given the entries in another order (in the log's
            // own for the keys, which a copy given them out of order takes long to judge).
            let mut copy = GroupLog::empty(log.group_id());
            copy.set_ceiling(ceiling_entries, ceiling_bytes);
            let mut all: Vec<Entry> = log.entries_in_order().into_iter().cloned().collect();
            if !by_bytes {
                all.sort_by_key(Entry::hash);
            }
            copy.insert_all(all);
            assert_eq!(copy.moved().map(|(h, _)| h), Some(moved.hash()));
            copy.follows(&new).unwrap();
        }
    }
}

/// At seven, a member that never signs on the raise still stops at its share: Bea writes,
/// after Ana raised the group to seven, a chain of her own on what she saw before the raise,
/// naming neither it nor anything signed on it. Each entry is kept, judged on what its
/// author saw, and the order puts the whole chain before the raise (Bea came in after Ana,
/// and the raise is ready no sooner than the first of the chain). The raise is signed on
/// none of them, so they were written apart from it and count in her share: those past it
/// apply to nothing, the log is not full, and Ana still writes in what is left. A raise to
/// seven Bea writes herself on top of her chain takes nothing out of her share: Ana's is
/// signed on none of the chain still. Every copy counts the same, given the entries in any
/// order.
#[test]
fn entries_signed_off_the_raise_to_seven_count_in_their_authors_share() {
    for own_raise in [false, true] {
        let (mut log, ana, bea, _) = with_keys(Level::Six);
        let stale = log.heads();
        let raise = log.raise_level(&ana.id, Level::Seven, 40).unwrap();
        assert_eq!(log.level(), Level::Seven);
        let ceiling = log.fill().entries + 100;
        log.set_ceiling(ceiling, CEILING.bytes);
        let group = log.group_id();
        let mut parents = stale;
        let mut chain = Vec::new();
        for k in 0..100 {
            let body = Body::Rename {
                name: format!("apart {k}"),
            };
            let entry = Entry::sign(&bea.id, group, parents, 1_000 + k, body);
            parents = vec![entry.hash()];
            chain.push(entry.hash());
            log.insert(entry).unwrap();
        }
        if own_raise {
            let body = Body::Level {
                level: Level::Seven.number(),
            };
            log.insert(Entry::sign(&bea.id, group, parents, 2_000, body))
                .unwrap();
        }
        let place = &log.full().order.place;
        assert!(chain.iter().all(|h| place[h] < place[&raise.hash()]));
        let share = usize::try_from(ceiling / 4 * 3).unwrap();
        let budget = &log.full().budget;
        let live = chain.iter().filter(|h| budget.live.contains(*h)).count();
        assert_eq!(live, share, "her chain stops at her share ({own_raise})");
        assert!(chain[..share].iter().all(|h| budget.live.contains(h)));
        // The first past it is past her share; each after it, signed on one past the
        // ceiling, is past the ceiling too.
        assert_eq!(budget.why_over(&chain[share]), PAST_SHARE);
        assert!(chain[share..].iter().all(|h| budget.over.contains(h)));
        // Her own raise, which the order puts first, is the first raise to seven: it goes
        // into the reserve and brings what it is signed on into the slack, as any first
        // raise does, which under a ceiling this low is all that is left.
        if !own_raise {
            assert!(!log.fill().full(), "{:?}", log.fill());
            let ana_wrote = rename_by(&mut log, &ana, 5_000).unwrap();
            assert!(log.state().applied.contains(&ana_wrote.hash()));
        }
        // Every copy, whatever came first: by hash, the newest first where it can, and
        // Ana's raise last.
        let mut by_hash: Vec<Entry> = log.entries().cloned().collect();
        by_hash.sort_by_key(Entry::hash);
        let in_order: Vec<Entry> = log.entries_in_order().into_iter().cloned().collect();
        let newest_first: Vec<Entry> = in_order.iter().rev().cloned().collect();
        let (mut raise_last, ana_raise): (Vec<Entry>, Vec<Entry>) =
            in_order.into_iter().partition(|e| e.hash() != raise.hash());
        raise_last.extend(ana_raise);
        for all in [by_hash, newest_first, raise_last] {
            let mut fresh = GroupLog::empty(group);
            fresh.set_ceiling(ceiling, CEILING.bytes);
            fresh.insert_all(all);
            assert_eq!(fresh.fill(), log.fill(), "{own_raise}");
            assert_eq!(fresh.state().applied, log.state().applied, "{own_raise}");
        }
    }
}

/// A move by the member above comes after the others followed a manager's and took people out
/// there: each device takes out of the log that applies who it had taken out, and the first
/// member who left on their own; nobody else, and nobody twice (audit 22-Dec).
#[test]
fn who_went_from_a_log_that_lost_goes_from_the_one_that_applies() {
    let (log, ana, bea, carlos) = full(Level::Seven);
    let (mut anas, mut beas) = (log.clone(), log.clone());
    let mut lost = beas.new_log_for_move(&bea.id, 40).unwrap();
    beas.move_to(&bea.id, &lost, 41).unwrap();
    let old = beas.clone();
    let mut new = anas.new_log_for_move(&ana.id, 42).unwrap();
    let by_ana = anas.move_to(&ana.id, &new, 43).unwrap();
    beas.insert(by_ana.clone()).unwrap();
    assert_eq!(beas.moved().map(|(h, _)| h), Some(by_ana.hash()));
    let again = |new: &mut GroupLog, by: &Device, lost: &GroupLog, t| {
        let mut written = Vec::new();
        new.again_after_lost_into(&by.id, &old, lost, t, &mut written)
            .unwrap();
        written
    };
    // Nobody went: nothing to write.
    assert!(again(&mut new, &bea, &lost, 50).is_empty());
    let mut left = lost.clone();
    lost.remove(&bea.id, carlos.key(), 51).unwrap();
    assert!(new.state().is_member(&carlos.key()));
    // Not by a device that did not take them out, though it is above them.
    assert!(again(&mut new.clone(), &ana, &lost, 52).is_empty());
    let mut taken = new.clone();
    assert_eq!(again(&mut taken, &bea, &lost, 52).len(), 1);
    assert!(!taken.state().is_member(&carlos.key()));
    assert!(taken.state().is_member(&ana.key()) && taken.state().is_member(&bea.key()));
    // Once: let in again there, they stay.
    assert!(again(&mut taken, &bea, &lost, 53).is_empty());
    taken.add(&ana.id, carlos.key(), "carlos", 54).unwrap();
    assert!(again(&mut taken, &bea, &lost, 55).is_empty());
    // Who left on their own.
    left.append(&carlos.id, Body::Leave, 51).unwrap();
    assert_eq!(again(&mut new.clone(), &ana, &left, 52).len(), 1);
    // Who was brought in there, added by who brought them, once; and not who is there from
    // the start, whom this log took out (audit 23-Dec).
    let dora = Device::new();
    let mut more = left.clone();
    more.add(&bea.id, dora.key(), "dora", 60).unwrap();
    new.remove(&ana.id, carlos.key(), 60).unwrap();
    assert!(again(&mut new.clone(), &ana, &more, 61).is_empty());
    assert_eq!(again(&mut new, &bea, &more, 61).len(), 1);
    let state = new.state();
    assert_eq!(state.members[&dora.key()].name, "dora");
    assert!(!state.is_member(&carlos.key()));
    assert!(again(&mut new, &bea, &more, 62).is_empty());
    new.remove(&ana.id, dora.key(), 63).unwrap();
    assert!(again(&mut new, &bea, &more, 64).is_empty());
}

/// Which move applies: whose, for a message.
fn whose(log: &GroupLog, moves: &[(&'static str, &Entry)]) -> &'static str {
    match log.moved() {
        None => "none",
        Some((hash, _)) => (moves.iter())
            .find(|(_, e)| e.hash() == hash)
            .map_or("another", |(who, _)| who),
    }
}

/// `log` and a copy of its entries given at once, in the order of their hashes.
fn and_afresh(log: &GroupLog) -> [GroupLog; 2] {
    let mut fresh = GroupLog::empty(log.group_id());
    fresh.set_ceiling(log.fill().max_entries, log.fill().max_bytes);
    let mut all: Vec<Entry> = log.entries().cloned().collect();
    all.sort_by_key(Entry::hash);
    fresh.insert_all(all);
    [log.clone(), fresh]
}

/// However little room is left under the ceiling, and whatever a member below writes on what
/// it saw before its late move, the move of the member above that the others followed stays
/// (audit 22-Dec, H1): both moves go past the ceiling, and who wrote them settles it.
#[test]
fn a_late_move_from_below_never_wins_by_the_room_left() {
    for (room, filler) in [(10, 0), (3, 0), (1, 0), (0, 0), (10, 10), (4, 4), (4, 3)] {
        let (mut log, ana, bea, _) = with_keys(Level::Seven);
        log.set_ceiling(log.fill().entries + room, CEILING.bytes);
        let mut copy = log.clone();
        // Signed on a change of Ana's own, which the filler puts past the ceiling.
        if room > 3 {
            rename_by(&mut copy, &ana, 39).unwrap();
        }
        let new = copy.new_log_for_move(&ana.id, 40).unwrap();
        let followed = copy.move_to(&ana.id, &new, 41).unwrap();
        let mut stale = log.clone();
        let mut late = Vec::new();
        for k in 0..filler {
            late.push(rename_by(&mut stale, &bea, 80_000 + k).unwrap());
        }
        let other = stale.new_log_for_move(&bea.id, 90_000).unwrap();
        let taken = stale.move_to(&bea.id, &other, 90_001).unwrap();
        late.push(taken.clone());
        copy.insert_all(late);
        for at in and_afresh(&copy) {
            let won = whose(&at, &[("Ana's", &followed), ("Bea's", &taken)]);
            assert_eq!(won, "Ana's", "room {room}, filler {filler}");
            at.follows(&new).unwrap();
        }
    }
}

/// Which move applies does not change with removals that have nothing to do with it, nor does
/// who is in: here Bea moves the log, Ana, above her, takes her out apart from that, and Dan
/// moves it too (audit 22-Dec, M2).
#[test]
fn unrelated_removals_never_change_which_move_applies() {
    let (mut log, ana, bea, carlos) = two_managers();
    let dan = Device::new();
    log.append(&ana.id, Body::SetManagers { first: Some(4) }, 4)
        .unwrap();
    for (level, t) in [(Level::Five, 5), (Level::Six, 6), (Level::Seven, 7)] {
        log.raise_level(&ana.id, level, t).unwrap();
    }
    log.add(&ana.id, dan.key(), "dan", 8).unwrap();
    let extra: Vec<Device> = (0..5).map(|_| Device::new()).collect();
    for (i, d) in extra.iter().enumerate() {
        log.add(&ana.id, d.key(), &format!("x{i}"), 9 + i as u64)
            .unwrap();
    }
    log.set_ceiling(log.fill().entries + 10, CEILING.bytes);
    // Moved by Bea once: she came first in the new log, so the order puts Ana's entries
    // before hers there.
    let mut two = log.new_log_for_move(&bea.id, 40).unwrap();
    assert_eq!(
        two.state().ladder[..4],
        [ana.key(), bea.key(), carlos.key(), dan.key()]
    );
    two.set_ceiling(two.fill().entries + 12, CEILING.bytes);
    let (mut anas, mut beas, mut dans) = (two.clone(), two.clone(), two.clone());
    let removal = anas.remove(&ana.id, bea.key(), 60).unwrap();
    let to_bea = beas.new_log_for_move(&bea.id, 60).unwrap();
    let by_bea = beas.move_to(&bea.id, &to_bea, 61).unwrap();
    let to_dan = dans.new_log_for_move(&dan.id, 60).unwrap();
    let by_dan = dans.move_to(&dan.id, &to_dan, 61).unwrap();
    let mut all = two.clone();
    all.insert_all([removal, by_bea.clone(), by_dan.clone()]);
    let mut seen = Vec::new();
    for (i, gone) in extra.iter().enumerate() {
        for at in and_afresh(&all) {
            seen.push((
                whose(&at, &[("Bea's", &by_bea), ("Dan's", &by_dan)]),
                at.state().is_member(&bea.key()),
            ));
        }
        let removal = anas.remove(&ana.id, gone.key(), 100 + i as u64).unwrap();
        all.insert(removal).unwrap();
    }
    assert!(seen.iter().all(|s| *s == seen[0]), "{seen:?}");
    assert_eq!(seen[0].0, "Dan's");
}

/// A move by a member above given last to a copy that applies another's, one entry after the
/// other: it comes to the same as all at once.
#[test]
fn a_move_from_above_given_last_applies_as_given_at_once() {
    let (log, ana, bea, _) = full(Level::Seven);
    let (mut anas, mut beas) = (log.clone(), log.clone());
    let new = beas.new_log_for_move(&bea.id, 40).unwrap();
    beas.move_to(&bea.id, &new, 41).unwrap();
    assert!(beas.moved().is_some());
    let new = anas.new_log_for_move(&ana.id, 42).unwrap();
    let by_ana = anas.move_to(&ana.id, &new, 43).unwrap();
    beas.insert(by_ana.clone()).unwrap();
    for at in and_afresh(&beas) {
        assert_eq!(at.moved().map(|(h, _)| h), Some(by_ana.hash()));
        assert_eq!(at.state().applied, beas.state().applied);
    }
}

/// Moves of many devices a manager brings in, each made a manager on a branch of its own: the
/// log stays bounded, and they never keep out the move of the member above.
#[test]
fn many_moves_from_below_keep_out_none_from_above() {
    let (mut log, ana, bea, _) = with_keys(Level::Seven);
    log.append(&ana.id, Body::SetManagers { first: Some(3) }, 30)
        .unwrap();
    let many: Vec<Device> = (0..MOVES_IN_RESERVE + 6).map(|_| Device::new()).collect();
    log.set_ceiling(log.fill().entries + 20, CEILING.bytes);
    let mut copy = log.clone();
    let new = copy.new_log_for_move(&ana.id, 40).unwrap();
    let by_ana = copy.move_to(&ana.id, &new, 41).unwrap();
    for (i, d) in many.iter().enumerate() {
        let mut branch = log.clone();
        let at = 50 + i as u64;
        let third = branch.state().ladder[2];
        branch.remove(&bea.id, third, at).unwrap();
        branch.add(&bea.id, d.key(), "d", at).unwrap();
        let to = branch.new_log_for_move(&d.id, at).unwrap();
        branch.move_to(&d.id, &to, at + 1).unwrap();
        copy.insert_all(branch.entries().cloned().collect::<Vec<_>>());
    }
    for at in and_afresh(&copy) {
        let moves = |h: &EntryHash| at.full().budget.reserves(h);
        assert_eq!(
            at.entries.keys().filter(|h| moves(h)).count(),
            MOVES_IN_RESERVE
        );
        assert_eq!(at.moved().map(|(h, _)| h), Some(by_ana.hash()));
        assert!(at.fill().entries <= at.fill().max_entries + 256 + 64 + MOVES_IN_RESERVE as u32);
        at.follows(&new).unwrap();
    }
}

/// A move to a log nobody has leaves the group a way out however little room is left: a
/// member above moves over it, and any member goes on in a new group without its author
/// (audit 22-Dec, M1).
#[test]
fn a_move_to_a_log_nobody_has_is_got_out_of_with_no_room_left() {
    for room in [10, 1, 0] {
        let (mut log, ana, bea, carlos) = with_keys(Level::Seven);
        log.set_ceiling(log.fill().entries + room, CEILING.bytes);
        let forged = Moved {
            to: GroupId::random().unwrap(),
            setup: [7; 32],
        };
        log.append(&bea.id, forged.body(), 30).unwrap();
        let without = BTreeSet::from([bea.key()]);
        let on = log.new_log_to_continue(&carlos.id, "x", &without, 40);
        let state = on.unwrap().state();
        assert!(state.is_member(&ana.key()) && !state.is_member(&bea.key()));
        let over = log.new_log_over_move(&ana.id, 50).unwrap();
        let moved = log.move_over(&ana.id, &over, 51).unwrap();
        for at in and_afresh(&log) {
            assert_eq!(at.moved().map(|(h, _)| h), Some(moved.hash()), "{room}");
            at.follows(&over).unwrap();
        }
    }
}

/// `n` renames by `who`, one on the other, with a client that no ceiling of its own holds.
fn flood_by(log: &mut GroupLog, who: &Device, n: u64) -> Vec<Entry> {
    (0..n)
        .map(|k| {
            let name = format!("f{k}");
            let on = log.heads();
            let t = 90_000 + k;
            let e = Entry::sign(&who.id, log.group_id(), on, t, Body::Rename { name });
            log.insert(e.clone()).unwrap();
            e
        })
        .collect()
}

/// A member below fills the log on what it saw long before the move the others followed, so
/// that hundreds of entries that move is signed on go past the ceiling: more than the slack
/// and the reserve hold. The move stays, whether the flood comes alone or with a move of its
/// author's, and the group is the one it saw (audit 23-Dec, H1).
#[test]
fn a_flood_from_below_never_takes_a_followed_move_away() {
    let (mut log, ana, bea, _) = with_keys(Level::Seven);
    log.set_ceiling(700, CEILING.bytes);
    let past = log.clone();
    let mut t = 100;
    while !log.may_move(&bea.key()) {
        rename_by(&mut log, &ana, t).unwrap();
        t += 1;
    }
    let name = log.state().name.clone();
    let new = log.new_log_for_move(&ana.id, 5000).unwrap();
    let followed = log.move_to(&ana.id, &new, 5001).unwrap();
    let mut hers = past.clone();
    let mut sent = Vec::new();
    while !hers.may_move(&bea.key()) {
        sent.extend(flood_by(&mut hers, &bea, 1));
    }
    let other = hers.new_log_for_move(&bea.id, 95_000).unwrap();
    let taken = hers.move_to(&bea.id, &other, 95_001).unwrap();
    let check = |at: &GroupLog, what: &str| {
        let won = whose(at, &[("Ana's", &followed), ("Bea's", &taken)]);
        assert_eq!(won, "Ana's", "{what}");
        let past = at.full().budget.past_ceiling().len();
        assert!(past > 320, "{past} past the ceiling");
        assert_eq!(at.state().name, name);
        at.follows(&new).unwrap();
    };
    log.insert_all(sent);
    check(&log, "the flood alone");
    log.insert(taken.clone()).unwrap();
    for at in and_afresh(&log) {
        check(&at, "with a move of Bea's");
    }
}

/// A manager moved down the ladder does not get its place back for a move by filling the log
/// on what it saw before that, which puts its way down past the ceiling: which move applies
/// is settled on all each of them is signed on (audit 23-Dec, H1).
#[test]
fn a_flood_undoes_no_way_down_the_ladder_for_a_move() {
    let (mut log, ana, bea, carlos) = with_keys(Level::Seven);
    log.append(&ana.id, Body::SetManagers { first: Some(3) }, 30)
        .unwrap();
    log.set_ceiling(200, CEILING.bytes);
    let past = log.clone();
    assert!(log.state().outranks(&bea.key(), &carlos.key()));
    let mut t = 100;
    while !log.may_move(&carlos.key()) {
        rename_by(&mut log, &ana, t).unwrap();
        t += 1;
    }
    log.append(&ana.id, Body::Demote { member: bea.key() }, 4000)
        .unwrap();
    let new = log.new_log_for_move(&carlos.id, 5000).unwrap();
    let followed = log.move_to(&carlos.id, &new, 5001).unwrap();
    let mut hers = past;
    let mut sent = Vec::new();
    while !hers.may_move(&bea.key()) {
        sent.extend(flood_by(&mut hers, &bea, 1));
    }
    let other = hers.new_log_for_move(&bea.id, 95_000).unwrap();
    let taken = hers.move_to(&bea.id, &other, 95_001).unwrap();
    sent.push(taken.clone());
    log.insert_all(sent);
    for at in and_afresh(&log) {
        let won = whose(&at, &[("Carlos's", &followed), ("Bea's", &taken)]);
        assert_eq!(won, "Carlos's");
        assert!(at.state().outranks(&carlos.key(), &bea.key()));
        at.follows(&new).unwrap();
    }
}

/// However many moves one manager writes, none of which holds, each later change settles the
/// log only a few times (audit 23-Dec, M2).
#[test]
fn many_moves_of_one_member_cost_little() {
    let (mut log, ana, bea, _) = with_keys(Level::Seven);
    log.set_ceiling(log.fill().entries + 90, CEILING.bytes);
    let mut t = 100;
    while !log.may_move(&bea.key()) {
        rename_by(&mut log, &ana, t).unwrap();
        t += 1;
    }
    let on = log.heads();
    let mut anas = log.clone();
    let mut all = vec![anas.remove(&ana.id, bea.key(), 50_000).unwrap()];
    all.extend((0..60).map(|k| {
        let to = GroupId::random().unwrap();
        let body = Moved { to, setup: [k; 32] }.body();
        Entry::sign(&bea.id, log.group_id(), on.clone(), 40_000, body)
    }));
    log.insert_all(all);
    drop(log.state());
    log.work_out_again();
    crate::work::Work::start();
    drop(log.state());
    let settled = crate::work::Work::done().settled;
    assert!(settled <= 12, "{settled} times");
}
