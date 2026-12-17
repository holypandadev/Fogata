//! Level seven: the boxes of a rotation go as far past the ceiling as a removal, and only
//! what can count fills a log (see [`Level::Seven`]).

use super::*;
use crate::{
    budget::{CEILING, PAST_CEILING},
    entry::{Changes, EpochLink, PqBoxes, PqKey, payload_digest},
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
