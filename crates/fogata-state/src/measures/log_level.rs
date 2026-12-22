//! Makers of the level two, three, five, six and seven corpora, run by hand (`--ignored`).

use super::*;

/// Makes the corpus of level two and what it judges of it, into the folder
/// `FOGATA_LEVEL_TWO_CORPUS` names; only when the corpus is made, and never while level two
/// judges the corpus there otherwise than [`JUDGED`] says.
#[test]
#[ignore]
fn write_the_level_two_corpus() {
    let dir = std::env::var_os("FOGATA_LEVEL_TWO_CORPUS").expect("FOGATA_LEVEL_TWO_CORPUS");
    if !CORPUS.is_empty() {
        assert_eq!(as_level_two(|| judged(&corpus_of(CORPUS))), judged_then());
    }
    let mut worlds: Vec<World> = [1, 2, 4].map(corpus_world).into();
    worlds.push(crafted_world());
    let bytes = corpus_bytes(&worlds);
    assert_eq!(corpus_of(&bytes).len(), worlds.len());
    let dir = std::path::Path::new(&dir);
    std::fs::write(dir.join("level-two.bin"), bytes).unwrap();
    std::fs::write(dir.join("level-two.txt"), as_level_two(|| judged(&worlds))).unwrap();
}

/// Makes the corpus of level three and what it judges of it, into the folder
/// `FOGATA_LEVEL_THREE_CORPUS` names: by the version that brought level three only, before
/// any later level, and never while level three judges the corpus there otherwise than
/// [`JUDGED_THREE`] says. Its worlds hold what level three was made for and what it left
/// open: rotations and removals for a few that it keeps and applies.
#[test]
#[ignore]
fn write_the_level_three_corpus() {
    let dir = std::env::var_os("FOGATA_LEVEL_THREE_CORPUS").expect("FOGATA_LEVEL_THREE_CORPUS");
    assert_eq!(
        Level::CURRENT,
        Level::Three,
        "made by the version of level three only"
    );
    if !CORPUS_THREE.is_empty() {
        let worlds = corpus_of(CORPUS_THREE);
        assert_eq!(as_level_three(|| judged_with(&worlds, false)), JUDGED_THREE);
    }
    // Even seeds: a run of the usual room, where the raise is not past its author's run
    // (the corpus of level two holds those).
    let worlds: Vec<World> = [2, 4, 6].map(level_three_world).into();
    // Each kind it holds: a group raised to three, named invites, and rotations and
    // removals for a few that apply there.
    let (mut rotations, mut removals) = (0, 0);
    for world in &worlds {
        let corpus = world.with_variants();
        let mut log = GroupLog::empty(corpus[0].group_id);
        log.set_run_room(world.run, RUN_ROOM.bytes);
        log.insert_all(corpus.iter().cloned());
        let state = log.state();
        assert_eq!(state.level, Level::Three);
        assert!(log.entries().any(|e| NamedInvite::of(&e.body).is_some()));
        for hash in &state.applied {
            if leaves_out_its_view(&log, hash) {
                match log.entries[hash].body {
                    Body::Rotate { .. } => rotations += 1,
                    Body::Remove { .. } => removals += 1,
                    _ => {}
                }
            }
        }
    }
    assert!(rotations > 0 && removals > 0, "{rotations} {removals}");
    let bytes = corpus_bytes(&worlds);
    assert_eq!(corpus_of(&bytes).len(), worlds.len());
    let dir = std::path::Path::new(&dir);
    std::fs::write(dir.join("level-three.bin"), bytes).unwrap();
    std::fs::write(
        dir.join("level-three.txt"),
        as_level_three(|| judged_with(&worlds, false)),
    )
    .unwrap();
}

/// Makes the corpus of level five and what it judges of it, into the folder
/// `FOGATA_LEVEL_FIVE_CORPUS` names: by the version that brought level five only, before
/// any later level, and never while level five judges the corpus there otherwise than
/// [`JUDGED_FIVE`] says. Its worlds hold what level five was made for: a log at its
/// ceiling, entries past it, a removal that still applies, a move, what is written apart
/// from it and a move forged by a member that is not first.
#[test]
#[ignore]
fn write_the_level_five_corpus() {
    let dir = std::env::var_os("FOGATA_LEVEL_FIVE_CORPUS").expect("FOGATA_LEVEL_FIVE_CORPUS");
    assert_eq!(
        Level::CURRENT,
        Level::Five,
        "made by the version of level five only"
    );
    if !CORPUS_FIVE.is_empty() {
        let worlds = corpus_five_of(CORPUS_FIVE);
        assert_eq!(as_level_five(|| judged_with(&worlds, false)), JUDGED_FIVE);
    }
    // The first three histories that reach five and move, judged as written: in some,
    // nobody manages by the time of the raise, or the first member cannot move.
    let judged = |world: &World| {
        let corpus = world.with_variants();
        let mut log = GroupLog::empty(corpus[0].group_id);
        world.rooms().set(&mut log);
        log.insert_all(corpus.iter().cloned());
        log
    };
    let plain: Vec<World> = (1..64)
        .map(level_five_corpus_world)
        .filter(|world| {
            let log = judged(world);
            log.state().log_level == Level::Five && log.moved().is_some()
        })
        .take(3)
        .collect();
    assert_eq!(plain.len(), 3);
    // Each also with its variants: entries like each, which push runs and the ceiling
    // further, and may leave the raise or the move past them.
    let mut worlds = Vec::new();
    for world in plain {
        let with = World {
            variants: true,
            entries: world.entries.clone(),
            devices: (world.devices.iter())
                .map(|d| DeviceIdentity::from_secret_bytes(&d.secret_bytes()))
                .collect(),
            ..world
        };
        worlds.extend([world, with]);
    }
    // In some world, a log at its ceiling with entries refused past it.
    let mut refused: BTreeMap<&str, usize> = BTreeMap::new();
    for world in &worlds {
        for (_, why) in &judged(world).state().rejected {
            *refused.entry(why).or_default() += 1;
        }
    }
    assert!(
        refused.contains_key(crate::budget::PAST_CEILING),
        "{refused:?}"
    );
    let bytes = corpus_five_bytes(&worlds);
    assert_eq!(corpus_five_of(&bytes).len(), worlds.len());
    let dir = std::path::Path::new(&dir);
    std::fs::write(dir.join("level-five.bin"), bytes).unwrap();
    std::fs::write(
        dir.join("level-five.txt"),
        as_level_five(|| judged_with(&worlds, false)),
    )
    .unwrap();
}

/// Makes the corpus of level six and what it judges of it, into the folder
/// `FOGATA_LEVEL_SIX_CORPUS` names: by the version that brought level six only (beta 14),
/// before any later level, and never while level six judges the corpus there otherwise
/// than [`JUDGED_SIX`] says. Its worlds hold what level six was made for: post-quantum keys,
/// rotations with their hybrid boxes, a removal and its boxes racing a flood to the ceiling,
/// keys and boxes written again, and `Level` entries naming the level after it.
#[test]
#[ignore]
fn write_the_level_six_corpus() {
    let dir = std::env::var_os("FOGATA_LEVEL_SIX_CORPUS").expect("FOGATA_LEVEL_SIX_CORPUS");
    assert_eq!(
        Level::CURRENT,
        Level::Six,
        "made by the version of level six only"
    );
    if !CORPUS_SIX.is_empty() {
        let worlds = corpus_five_of(CORPUS_SIX);
        assert_eq!(as_level_six(|| judged_with(&worlds, false)), JUDGED_SIX);
    }
    let judged = |world: &World| {
        let corpus = world.with_variants();
        let mut log = GroupLog::empty(corpus[0].group_id);
        world.rooms().set(&mut log);
        log.insert_all(corpus.iter().cloned());
        log
    };
    // The first three even histories (the usual room for a run) that reach six with keys
    // and boxes, and refuse entries past the ceiling.
    let worlds: Vec<World> = (1..64)
        .map(|k| level_six_corpus_world(2 * k))
        .filter(|world| {
            let log = judged(world);
            let state = log.state();
            state.level == Level::Six
                && !state.pq_keys.is_empty()
                && state
                    .applied
                    .iter()
                    .any(|h| PqBoxes::of(&log.entries[h].body).is_some())
                && (state.rejected.iter()).any(|(_, why)| *why == crate::budget::PAST_CEILING)
        })
        .take(3)
        .collect();
    assert_eq!(worlds.len(), 3);
    let bytes = corpus_five_bytes(&worlds);
    assert_eq!(corpus_five_of(&bytes).len(), worlds.len());
    let dir = std::path::Path::new(&dir);
    std::fs::write(dir.join("level-six.bin"), bytes).unwrap();
    std::fs::write(
        dir.join("level-six.txt"),
        as_level_six(|| judged_with(&worlds, false)),
    )
    .unwrap();
}

/// Makes the corpus of level seven and what it judges of it, into the folder
/// `FOGATA_LEVEL_SEVEN_CORPUS` names: by the version that brought level seven only, before
/// any later level, and never while level seven judges the corpus there otherwise than
/// [`JUDGED_SEVEN`] says. Its worlds hold what level seven was made for: boxes in the slack,
/// keys, boxes, Commits and Resyncs that count as nothing, a manager's move and the step
/// down its new log starts with, a member's share of a log, a manager's move of a log
/// holding one, and two moves made apart from each other.
#[test]
#[ignore]
fn write_the_level_seven_corpus() {
    let dir = std::env::var_os("FOGATA_LEVEL_SEVEN_CORPUS").expect("FOGATA_LEVEL_SEVEN_CORPUS");
    assert_eq!(
        Level::CURRENT,
        Level::Seven,
        "made by the version of level seven only"
    );
    if !CORPUS_SEVEN.is_empty() {
        let worlds = corpus_five_of(CORPUS_SEVEN);
        assert_eq!(as_level_seven(|| judged_with(&worlds, false)), JUDGED_SEVEN);
    }
    // The first three even histories (the usual room for a run) that reach seven with keys
    // and boxes, fill the log for a move, and that a manager not first moves; with
    // the new log of each, which starts with that manager's step down, where it wrote alone
    // past its share and then moved that log, holding a share but not full for a move; and
    // the old one with a move by the first member apart from the manager's.
    let mut worlds = Vec::new();
    for k in 1..64 {
        if worlds.len() == 9 {
            break;
        }
        let Some([old, new, rival]) = level_seven_corpus_worlds(2 * k) else {
            continue;
        };
        let (was, now) = (
            judged_world(&old, old.entries.iter().cloned()),
            judged_world(&new, new.entries.iter().cloned()),
        );
        let state = was.state();
        let moved_by_manager = was
            .moved()
            .is_some_and(|(h, _)| state.ladder.first() != Some(&was.entries[&h].author));
        let stepped =
            (now.state().applied.iter()).any(|h| StepDown::of(&now.entries[h].body).is_some());
        let new_state = now.state();
        let moved_holding_a_share = now
            .moved()
            .is_some_and(|(h, _)| new_state.ladder.first() != Some(&now.entries[&h].author))
            && now.fill().nearly_full_for_move()
            && !now.fill().full_for_move();
        // Of the two moves made apart, the first member's applies, though the other came
        // first in the order and little room was left.
        let both = judged_world(&rival, rival.entries.iter().cloned());
        let first = both.state().ladder.first().copied();
        let mut moves =
            (both.entries_in_order().into_iter()).filter(|e| Moved::of(&e.body).is_some());
        let first_wins = (both.moved())
            .is_some_and(|(h, _)| Some(both.entries[&h].author) == first)
            && moves.next().is_some_and(|e| Some(e.author) != first);
        if state.level == Level::Seven
            && first_wins
            && (state.applied.iter()).any(|h| PqBoxes::of(&was.entries[h].body).is_some())
            && was.fill().full_for_move()
            && moved_by_manager
            && now.state().level == Level::Seven
            && stepped
            && moved_holding_a_share
        {
            worlds.extend([old, new, rival]);
        }
    }
    assert_eq!(worlds.len(), 9);
    let bytes = corpus_five_bytes(&worlds);
    assert_eq!(corpus_five_of(&bytes).len(), worlds.len());
    let dir = std::path::Path::new(&dir);
    std::fs::write(dir.join("level-seven.bin"), bytes).unwrap();
    std::fs::write(
        dir.join("level-seven.txt"),
        as_level_seven(|| judged_with(&worlds, false)),
    )
    .unwrap();
}
