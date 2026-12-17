//! Level six: epoch secrets sealed with the hybrid seal (X25519 and ML-KEM-768) to the
//! members that published a post-quantum key.

use fogata_crypto::{HybridSealed, PqPublicKey};
use fogata_state_before as before;

use super::*;
use crate::entry::{PQ_BOXES_KIND, PQ_KEY_KIND, PqBoxes, PqKey, secret_context};

/// `f` run as a copy of the version that brought level five judges.
fn as_level_five<T>(f: impl FnOnce() -> T) -> T {
    crate::state::HIGHEST.with(|h| h.set(Level::Five));
    let out = f();
    crate::state::HIGHEST.with(|h| h.set(Level::CURRENT));
    out
}

/// Ana's group (Bea managing too, Carlos a member) raised to six.
fn at_six() -> (GroupLog, Device, Device, Device) {
    let (mut log, ana, bea, carlos) = two_managers();
    log.raise_level(&ana.id, Level::Five, 5).unwrap();
    log.raise_level(&ana.id, Level::Six, 6).unwrap();
    assert_eq!(log.level(), Level::Six);
    (log, ana, bea, carlos)
}

/// The current epoch's secret as `device` reads it.
fn keys_of(log: &GroupLog, device: &Device) -> Option<[u8; 32]> {
    let current = log.state().current_epoch()?.id;
    all_of(log, device).remove(&current)
}

/// Every epoch secret `device` reads.
fn all_of(log: &GroupLog, device: &Device) -> BTreeMap<EpochId, [u8; 32]> {
    log.secrets(&device.id)
        .into_iter()
        .map(|(e, s)| (e, *s.as_bytes()))
        .collect()
}

/// The secret in `device`'s own box of rotation `entry`, opened as level five would open it.
fn classic_box(log: &GroupLog, entry: &Entry, device: &Device) -> Option<[u8; 32]> {
    let rotation = match &entry.body {
        Body::Rotate { rotation } | Body::Remove { rotation, .. } => rotation,
        _ => return None,
    };
    let (_, sealed) = rotation.sealed.iter().find(|(k, _)| *k == device.key())?;
    let bytes = sealed
        .open(
            &device.id,
            &secret_context(&log.group_id(), &rotation.epoch),
        )
        .ok()?;
    bytes.as_slice().try_into().ok()
}

fn commitment_of(entry: &Entry) -> [u8; 32] {
    match &entry.body {
        Body::Rotate { rotation } | Body::Remove { rotation, .. } => rotation.commitment,
        _ => panic!("not a rotation"),
    }
}

fn last_pq_boxes(log: &GroupLog, rotation: &Entry) -> PqBoxes {
    let at = log.pq_boxes_of(&rotation.hash());
    assert_eq!(at.len(), 1, "one PqBoxes beside the rotation");
    PqBoxes::of(&log.get(&at[0]).unwrap().body).unwrap()
}

#[test]
fn members_publish_their_key_once_and_only_at_six() {
    let (mut log, ana, bea, carlos) = two_managers();
    assert_eq!(log.publish_pq_key(&ana.id, 5).unwrap(), None, "below six");
    log.raise_level(&ana.id, Level::Five, 6).unwrap();
    assert_eq!(log.publish_pq_key(&ana.id, 7).unwrap(), None, "below six");
    log.raise_level(&ana.id, Level::Six, 8).unwrap();
    let published = log.publish_pq_key(&ana.id, 9).unwrap().unwrap();
    assert_eq!(
        PqKey::of(&published.body).unwrap().key,
        ana.id.pq_public(),
        "the device's own key"
    );
    assert_eq!(log.publish_pq_key(&ana.id, 10).unwrap(), None, "once");
    log.publish_pq_key(&bea.id, 11).unwrap().unwrap();
    let state = log.state();
    assert_eq!(state.pq_keys.len(), 2);
    assert_eq!(state.pq_keys[&bea.key()], bea.id.pq_public());
    assert!(!state.pq_keys.contains_key(&carlos.key()));
    // Not a member: nothing to publish, and an entry it signs anyway is refused.
    let stranger = Device::new();
    assert_eq!(log.publish_pq_key(&stranger.id, 12).unwrap(), None);
    let forged = Entry::sign(
        &stranger.id,
        log.group_id(),
        log.heads(),
        13,
        PqKey {
            key: stranger.id.pq_public(),
        }
        .body(),
    );
    assert!(log.insert(forged).is_err());
    // A key of a member that is not the one it derives (written by hand here; a version
    // that derived it otherwise would do the same) counts until the device publishes its own:
    // it is never locked out of the boxes it can open.
    let stale = Entry::sign(
        &carlos.id,
        log.group_id(),
        log.heads(),
        14,
        PqKey {
            key: bea.id.pq_public(),
        }
        .body(),
    );
    log.insert(stale).unwrap();
    assert_eq!(log.state().pq_keys[&carlos.key()], bea.id.pq_public());
    let own = log.publish_pq_key(&carlos.id, 15).unwrap().unwrap();
    assert_eq!(PqKey::of(&own.body).unwrap().key, carlos.id.pq_public());
    assert_eq!(log.state().pq_keys[&carlos.key()], carlos.id.pq_public());
    assert_eq!(log.publish_pq_key(&carlos.id, 16).unwrap(), None);
    // Another install of Bea's identity that derives another key publishes it; this one,
    // which published its own before, does not publish it again: they do not replace each
    // other for ever, and the last one stands.
    let other_install = Entry::sign(
        &bea.id,
        log.group_id(),
        log.heads(),
        17,
        PqKey {
            key: ana.id.pq_public(),
        }
        .body(),
    );
    log.insert(other_install).unwrap();
    assert_eq!(log.state().pq_keys[&bea.key()], ana.id.pq_public());
    assert_eq!(log.publish_pq_key(&bea.id, 18).unwrap(), None);
    // and the next epoch is hybrid to Carlos's own key: he reads it.
    let rotation = log.rotate(&ana.id, 19).unwrap();
    assert!(
        last_pq_boxes(&log, &rotation)
            .boxes
            .iter()
            .any(|(k, _)| *k == carlos.key())
    );
    assert_eq!(keys_of(&log, &carlos), keys_of(&log, &ana));
    assert!(keys_of(&log, &carlos).is_some());
}

/// Boxes that do not fit (here the author's run has room for the rotation alone) take the
/// rotation with them: what is written instead is a rotation sealed with X25519 alone, which
/// every member reads, and the epoch is sealed again once there is room. Never a rotation
/// whose epoch the members with a key cannot read.
#[test]
fn a_rotation_whose_boxes_do_not_fit_is_written_with_x25519_alone() {
    for removal in [false, true] {
        let (mut log, ana, bea, carlos) = at_six();
        for (d, t) in [(&ana, 10), (&bea, 11), (&carlos, 12)] {
            log.publish_pq_key(&d.id, t).unwrap().unwrap();
        }
        let used = log.full().budget.run_of(&ana.key());
        // Room for what every member wrote so far and a rotation (under 1 KB with three
        // members), not for its boxes (three of 1,260 bytes).
        assert!(used.bytes < 1_000);
        log.set_run_room(RUN_ROOM.entries, 3_000);
        assert_eq!(log.state().pq_keys.len(), 3, "what was written still fits");
        let epochs = log.state().epochs.len();
        let entry = if removal {
            log.remove(&ana.id, carlos.key(), 13).unwrap()
        } else {
            log.rotate(&ana.id, 13).unwrap()
        };
        assert!(log.pq_boxes_of(&entry.hash()).is_empty());
        let state = log.state();
        assert_eq!(state.epochs.len(), epochs + 1);
        assert_eq!(state.current_epoch().unwrap().id, epoch_of(&entry));
        assert_eq!(
            log.hashes()
                .filter(|h| matches!(
                    log.get(h).unwrap().body,
                    Body::Rotate { .. } | Body::Remove { .. }
                ))
                .count(),
            1,
            "the rotation without its boxes is forgotten"
        );
        let keys = keys_of(&log, &ana).unwrap();
        assert_eq!(keys_of(&log, &bea).unwrap(), keys);
        assert!(log.current_key_problem(&bea.id, &state).is_none());
        if removal {
            assert!(!state.is_member(&carlos.key()));
            assert!(keys_of(&log, &carlos).is_none());
        } else {
            assert_eq!(keys_of(&log, &carlos).unwrap(), keys);
        }
        // Sealed with X25519 alone to members with a key: not sealed again at once, though
        // every member has a key (it would not fit either), but after the wait, and only
        // once the rotation and its boxes fit.
        assert!(!log.pq_reseal_fits(&ana.key()));
        assert!(!log.pq_rotation_due(14, true));
        let since = log.state().current_epoch().unwrap().since_ms;
        assert!(log.pq_rotation_due(since + PQ_ROTATION_WAIT_MS, true));
        log.set_run_room(RUN_ROOM.entries, RUN_ROOM.bytes);
        assert!(log.pq_reseal_fits(&ana.key()));
        let again = log.rotate(&ana.id, since + PQ_ROTATION_WAIT_MS).unwrap();
        assert!(!log.pq_boxes_of(&again.hash()).is_empty());
        assert!(!log.pq_rotation_due(u64::MAX, true));
    }
}

/// A manager's heartbeat, as the network runs it (`rotate_if_not_hybrid`: due, and the
/// rotation and its boxes fit), never writes rotation after rotation sealed with X25519 alone
/// when the boxes do not fit: at most one, however many heartbeats and days go by.
#[test]
fn a_reseal_that_does_not_fit_is_not_tried_again_and_again() {
    let (mut log, ana, bea, carlos) = at_six();
    for (d, t) in [(&ana, 10), (&bea, 11), (&carlos, 12)] {
        log.publish_pq_key(&d.id, t).unwrap().unwrap();
    }
    log.set_run_room(RUN_ROOM.entries, 3_000);
    assert_eq!(log.state().pq_keys.len(), 3);
    let rotations = |log: &GroupLog| {
        log.hashes()
            .filter(|h| matches!(log.get(h).unwrap().body, Body::Rotate { .. }))
            .count()
    };
    let before = rotations(&log);
    for i in 0..40u64 {
        // A heartbeat every hour, then a day apart.
        let now = 13
            + if i < 20 {
                i * 3_600_000
            } else {
                i * PQ_ROTATION_WAIT_MS
            };
        if log.pq_rotation_due(now, true) && log.pq_reseal_fits(&ana.key()) {
            log.rotate(&ana.id, now).unwrap();
        }
    }
    assert!(
        rotations(&log) - before <= 1,
        "{}",
        rotations(&log) - before
    );
    // Even written anyway (a rotation that falls back to X25519 alone), the next is not due
    // at once.
    log.rotate(&ana.id, 50 * PQ_ROTATION_WAIT_MS).unwrap();
    assert!(!log.pq_rotation_due(50 * PQ_ROTATION_WAIT_MS + 1, true));
}

/// A key or boxes written where their author had not seen the raise to six (here a key by
/// hand at five) stay a kind their author's level did not know: no part of a run, nor
/// applied, though the log is ordered at six later. One written after the raise is.
#[test]
fn only_what_its_author_wrote_after_the_raise_counts_in_its_run() {
    let (mut log, ana, bea, _) = two_managers();
    log.raise_level(&ana.id, Level::Five, 5).unwrap();
    let before = Entry::sign(
        &bea.id,
        log.group_id(),
        log.heads(),
        6,
        PqKey {
            key: bea.id.pq_public(),
        }
        .body(),
    );
    log.insert(before.clone()).unwrap();
    let run = log.full().budget.run_of(&bea.key());
    log.raise_level(&ana.id, Level::Six, 7).unwrap();
    assert_eq!(log.full().budget.run_of(&bea.key()), run);
    assert!(!log.full().budget.live.contains(&before.hash()));
    assert!(!log.state().applied.contains(&before.hash()));
    // A fresh copy, given everything at once, makes the same of it.
    let mut copy = GroupLog::empty(log.group_id());
    copy.insert_all(log.entries().cloned());
    assert!(!copy.full().budget.live.contains(&before.hash()));
    assert!(copy.state().pq_keys.is_empty());
    let after = log.publish_pq_key(&bea.id, 8).unwrap().unwrap();
    assert!(log.full().budget.live.contains(&after.hash()));
    assert_eq!(
        log.full().budget.run_of(&bea.key()).entries,
        run.entries + 1
    );
}

/// All members with a key: every box of the rotation holds a filler, and every member reads
/// the epoch from its hybrid box; a copy made from the entries alone reads it the same.
#[test]
fn a_group_whose_members_all_published_seals_every_secret_hybrid() {
    let (mut log, ana, bea, carlos) = at_six();
    for (d, t) in [(&ana, 10), (&bea, 11), (&carlos, 12)] {
        log.publish_pq_key(&d.id, t).unwrap().unwrap();
    }
    assert!(log.pq_rotation_due(13, true), "every member published");
    assert!(
        !log.pq_rotation_due(13, false),
        "for the first manager only, so soon"
    );
    let rotation = log.rotate(&ana.id, 14).unwrap();
    let boxes = last_pq_boxes(&log, &rotation);
    let mut boxed: Vec<_> = boxes.boxes.iter().map(|(k, _)| *k).collect();
    boxed.sort();
    let mut all = vec![ana.key(), bea.key(), carlos.key()];
    all.sort();
    assert_eq!(boxed, all);
    let keys = keys_of(&log, &ana).unwrap();
    for d in [&bea, &carlos] {
        assert_eq!(keys_of(&log, d).unwrap(), keys);
        // What its own box holds is not the secret: the commitment does not match it.
        let filler = classic_box(&log, &rotation, d).unwrap();
        let filler = GroupSecret::from_bytes(&filler).unwrap();
        assert_ne!(
            commitment(&epoch_of(&rotation), &filler),
            commitment_of(&rotation)
        );
    }
    assert!(!log.pq_rotation_due(u64::MAX, true), "nothing left classic");
    let mut copy = GroupLog::empty(log.group_id());
    copy.insert_all(log.entries().cloned());
    assert_eq!(keys_of(&copy, &carlos).unwrap(), keys);
    assert_eq!(all_of(&copy, &bea), all_of(&log, &bea));
}

fn epoch_of(entry: &Entry) -> EpochId {
    match &entry.body {
        Body::Rotate { rotation } | Body::Remove { rotation, .. } => rotation.epoch,
        _ => panic!("not a rotation"),
    }
}

/// A member without a key gets the secret in its own box, as before, and the others in a
/// hybrid box; once it publishes one, a manager rotates again and every box is hybrid. Old
/// epochs stay readable throughout.
#[test]
fn a_member_without_a_key_gets_its_box_as_before_until_it_publishes_one() {
    let (mut log, ana, bea, carlos) = at_six();
    let before_six = all_of(&log, &carlos);
    log.publish_pq_key(&ana.id, 10).unwrap().unwrap();
    log.publish_pq_key(&bea.id, 11).unwrap().unwrap();
    // Carlos has no key yet: no rotation until a day after the epoch began.
    let since = log.state().current_epoch().unwrap().since_ms;
    assert!(!log.pq_rotation_due(12, true));
    assert!(log.pq_rotation_due(since + PQ_ROTATION_WAIT_MS, true));
    assert!(log.pq_rotation_due(since + PQ_ROTATION_WAIT_MS, false));
    let first = log.rotate(&ana.id, 13).unwrap();
    let boxes = last_pq_boxes(&log, &first);
    assert!(boxes.boxes.iter().all(|(k, _)| *k != carlos.key()));
    assert_eq!(boxes.boxes.len(), 2);
    let keys = keys_of(&log, &carlos).unwrap();
    assert_eq!(keys_of(&log, &ana).unwrap(), keys);
    assert_eq!(keys_of(&log, &bea).unwrap(), keys);
    let secret = classic_box(&log, &first, &carlos).unwrap();
    assert_eq!(
        commitment(
            &epoch_of(&first),
            &GroupSecret::from_bytes(&secret).unwrap()
        ),
        commitment_of(&first),
        "Carlos's own box holds the secret"
    );
    assert!(
        !log.pq_rotation_due(u64::MAX, true),
        "Carlos has no key to seal to"
    );
    log.publish_pq_key(&carlos.id, 14).unwrap().unwrap();
    assert!(log.pq_rotation_due(15, true));
    let second = log.rotate(&bea.id, 16).unwrap();
    assert_eq!(last_pq_boxes(&log, &second).boxes.len(), 3);
    assert!(!log.pq_rotation_due(u64::MAX, true));
    let all = all_of(&log, &carlos);
    for (n, k) in &before_six {
        assert_eq!(
            all.get(n),
            Some(k),
            "an epoch from before six stays readable"
        );
    }
    assert_eq!(all.len(), before_six.len() + 2);
}

/// A newcomer is given the current secret with X25519 alone (it has no key yet), so once it
/// publishes one the epoch is rotated.
#[test]
fn a_newcomer_publishing_its_key_brings_a_rotation() {
    let (mut log, ana, bea, carlos) = at_six();
    for (d, t) in [(&ana, 10), (&bea, 11), (&carlos, 12)] {
        log.publish_pq_key(&d.id, t).unwrap().unwrap();
    }
    log.rotate(&ana.id, 13).unwrap();
    assert!(!log.pq_rotation_due(u64::MAX, true));
    let dani = Device::new();
    log.add(&ana.id, dani.key(), "dani", 14).unwrap();
    assert!(keys_of(&log, &dani).is_some());
    assert!(
        !log.pq_rotation_due(15, true),
        "Dani has no key yet: nothing better to do"
    );
    log.publish_pq_key(&dani.id, 16).unwrap().unwrap();
    assert!(log.pq_rotation_due(17, true));
    let rotation = log.rotate(&ana.id, 18).unwrap();
    assert_eq!(last_pq_boxes(&log, &rotation).boxes.len(), 4);
    assert_eq!(keys_of(&log, &dani), keys_of(&log, &ana));
}

/// After a member leaves or is removed, the new epoch goes to the others only, hybrid to
/// those with a key.
#[test]
fn the_epoch_after_a_member_goes_is_hybrid_and_not_for_it() {
    let (mut log, ana, bea, carlos) = at_six();
    for (d, t) in [(&ana, 10), (&bea, 11), (&carlos, 12)] {
        log.publish_pq_key(&d.id, t).unwrap().unwrap();
    }
    let removal = log.remove(&ana.id, carlos.key(), 13).unwrap();
    let boxes = last_pq_boxes(&log, &removal);
    assert_eq!(boxes.boxes.len(), 2);
    assert!(keys_of(&log, &carlos).is_none());
    assert_eq!(keys_of(&log, &bea), keys_of(&log, &ana));
    // Bea leaves: Ana, still holding the current secret, starts another epoch for herself.
    let leave = log.append(&bea.id, Body::Leave, 14).unwrap();
    assert!(log.get(&leave.hash()).is_some());
    let rotation = log.rotate(&ana.id, 15).unwrap();
    let boxes = last_pq_boxes(&log, &rotation);
    assert_eq!(
        boxes.boxes.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
        vec![ana.key()]
    );
    assert!(keys_of(&log, &bea).is_none());
    assert!(keys_of(&log, &ana).is_some());
}

/// Hybrid boxes count only from the rotation's author and only to its commitment: boxes by
/// another member, or for another rotation, give nothing, and nobody is kept from the key
/// by them.
#[test]
fn boxes_by_anyone_but_the_rotation_author_give_nothing() {
    let (mut log, ana, bea, carlos) = at_six();
    for (d, t) in [(&ana, 10), (&bea, 11), (&carlos, 12)] {
        log.publish_pq_key(&d.id, t).unwrap().unwrap();
    }
    let rotation = log.rotate(&ana.id, 13).unwrap();
    let keys = keys_of(&log, &carlos).unwrap();
    // Bea writes boxes for Ana's rotation with another secret: a member may, it changes
    // nothing, and the order puts them where it likes.
    let context = secret_context(&log.group_id(), &epoch_of(&rotation));
    let other = GroupSecret::generate().unwrap();
    let forged = PqBoxes {
        rotation: rotation.hash(),
        boxes: vec![(
            carlos.key(),
            HybridSealed::seal(
                &carlos.key(),
                &carlos.id.pq_public(),
                &context,
                other.as_bytes(),
            )
            .unwrap(),
        )],
    };
    let forged = Entry::sign(
        &bea.id,
        log.group_id(),
        vec![rotation.hash()],
        14,
        forged.body(),
    );
    log.insert(forged.clone()).unwrap();
    assert!(log.state().applied.contains(&forged.hash()));
    assert_eq!(log.pq_boxes_of(&rotation.hash()).len(), 1);
    assert_eq!(keys_of(&log, &carlos).unwrap(), keys);
    // Ana's own boxes moved to another rotation of hers open to nothing there.
    let real = last_pq_boxes(&log, &rotation);
    let later = log.rotate(&ana.id, 15).unwrap();
    let moved = Entry::sign(
        &ana.id,
        log.group_id(),
        log.heads(),
        16,
        PqBoxes {
            rotation: later.hash(),
            boxes: real.boxes,
        }
        .body(),
    );
    log.insert(moved).unwrap();
    assert_eq!(all_of(&log, &carlos), all_of(&log, &ana));
}

/// What a rotation and its boxes take for a full group, every member with a key, stays
/// under the longest entry; and boxes past the members a group takes, out of order, or not
/// holding one secret, are not a `PqBoxes` at all.
#[test]
fn the_boxes_of_a_full_group_fit_in_an_entry_and_no_more_are_read() {
    let devices: Vec<DeviceIdentity> = (0..usize::from(MAX_MEMBERS))
        .map(|_| DeviceIdentity::generate().unwrap())
        .collect();
    let group = GroupId::random().unwrap();
    let keys: BTreeMap<DevicePublicKey, PqPublicKey> = devices
        .iter()
        .map(|d| (d.public_key(), d.pq_public()))
        .collect();
    let (rotation, boxes, _) = Rotation::new_hybrid(&group, keys.keys().copied(), &keys).unwrap();
    assert_eq!(boxes.len(), usize::from(MAX_MEMBERS));
    assert_eq!(
        PqBoxes::BOX_LEN,
        1260,
        "as the architecture document has it"
    );
    let body = PqBoxes {
        rotation: [7; 32],
        boxes: boxes.clone(),
    }
    .body();
    let entry = Entry::sign(&devices[0], group, vec![[1; 32]], 1, body.clone());
    let len = entry.encode().len();
    assert!(len <= MAX_ENTRY_BYTES, "{len}");
    assert_eq!(
        len - Entry::sign(
            &devices[0],
            group,
            vec![[1; 32]],
            1,
            PqBoxes {
                rotation: [7; 32],
                boxes: vec![],
            }
            .body()
        )
        .encode()
        .len(),
        usize::from(MAX_MEMBERS) * PqBoxes::BOX_LEN
    );
    let rotate = Entry::sign(
        &devices[0],
        group,
        vec![[1; 32]],
        1,
        Body::Rotate { rotation },
    );
    assert!(rotate.encode().len() <= MAX_ENTRY_BYTES);
    assert!(PqBoxes::of(&body).is_some());
    // One more box than members.
    let mut more = boxes.clone();
    let extra = DeviceIdentity::generate().unwrap();
    more.push((
        extra.public_key(),
        HybridSealed::seal(&extra.public_key(), &extra.pq_public(), b"c", &[0; 32]).unwrap(),
    ));
    more.sort_by_key(|(k, _)| *k);
    let too_many = PqBoxes {
        rotation: [7; 32],
        boxes: more,
    };
    assert_eq!(PqBoxes::of(&too_many.body()), None);
    // Out of order.
    let mut swapped = boxes.clone();
    swapped.swap(0, 1);
    let swapped = PqBoxes {
        rotation: [7; 32],
        boxes: swapped,
    };
    assert_eq!(PqBoxes::of(&swapped.body()), None);
    // Not one secret.
    let mut long = boxes[..1].to_vec();
    long[0].1 = HybridSealed::seal(&long[0].0, &keys[&long[0].0], b"c", &[0; 33]).unwrap();
    assert_eq!(
        PqBoxes::of(
            &PqBoxes {
                rotation: [7; 32],
                boxes: long
            }
            .body()
        ),
        None
    );
    // A key that is not one.
    let Body::Unknown { mut bytes, .. } = PqKey {
        key: devices[0].pq_public(),
    }
    .body() else {
        unreachable!()
    };
    bytes[0] = 0xff;
    bytes[1] = 0xff;
    assert_eq!(
        PqKey::of(&Body::Unknown {
            kind: PQ_KEY_KIND,
            bytes
        }),
        None
    );
}

/// The fogata-state of level one and a copy of level five keep a key and boxes as kinds they
/// do not know; a copy of level five given a log at six stops at the raise and is told it is
/// behind (its person is told to update), rather than missing keys.
#[test]
fn copies_before_six_keep_the_new_kinds_as_unknown_and_stop_at_the_raise() {
    let (mut log, ana, bea, carlos) = two_managers();
    log.raise_level(&ana.id, Level::Five, 5).unwrap();
    let group = log.group_id();
    // Written by hand below six: kept as a kind this level does not know.
    let key = Entry::sign(
        &bea.id,
        group,
        log.heads(),
        6,
        PqKey {
            key: bea.id.pq_public(),
        }
        .body(),
    );
    log.insert(key.clone()).unwrap();
    assert!(!log.state().applied.contains(&key.hash()));
    assert!(log.state().pq_keys.is_empty());
    assert!(matches!(
        before::Entry::decode(&key.encode()).unwrap().body,
        before::Body::Unknown {
            kind: PQ_KEY_KIND,
            ..
        }
    ));
    let raise = log.raise_level(&ana.id, Level::Six, 7).unwrap();
    // The key written below six does not count at six: it is published again.
    assert!(log.state().pq_keys.is_empty());
    log.publish_pq_key(&bea.id, 8).unwrap().unwrap();
    log.publish_pq_key(&ana.id, 9).unwrap().unwrap();
    let rotation = log.rotate(&ana.id, 10).unwrap();
    let boxes = log.pq_boxes_of(&rotation.hash());
    assert_eq!(boxes.len(), 1);
    let boxes = log.get(&boxes[0]).unwrap().clone();
    assert!(matches!(
        before::Entry::decode(&boxes.encode()).unwrap().body,
        before::Body::Unknown {
            kind: PQ_BOXES_KIND,
            ..
        }
    ));
    as_level_five(|| {
        let mut at_five = GroupLog::empty(group);
        assert!(at_five.insert_some(log.entries().cloned()).ahead);
        assert_eq!(at_five.level(), Level::Five);
        assert_eq!(at_five.level_ahead(), Some(Level::Six.number()));
        assert!(at_five.get(&raise.hash()).is_none());
        // It never reads an epoch from after the raise.
        assert!(
            !at_five
                .all_keys(&carlos.id)
                .contains_key(&epoch_number(&epoch_of(&rotation)))
        );
    });
}

/// A device given the rotation before the boxes beside it waits for them rather than taking
/// the epoch as one it was left out of (its manager would rotate again).
#[test]
fn a_rotation_whose_boxes_have_not_come_is_awaited() {
    let (mut log, ana, bea, carlos) = at_six();
    for (d, t) in [(&ana, 10), (&bea, 11), (&carlos, 12)] {
        log.publish_pq_key(&d.id, t).unwrap().unwrap();
    }
    let rotation = log.rotate(&ana.id, 13).unwrap();
    let boxes = log.pq_boxes_of(&rotation.hash());
    let mut copy = GroupLog::empty(log.group_id());
    copy.insert_all(
        log.entries()
            .filter(|e| !boxes.contains(&e.hash()))
            .cloned(),
    );
    assert!(keys_of(&copy, &bea).is_none());
    assert!(copy.awaiting_pq_boxes(&bea.id));
    copy.insert_all(log.entries().cloned());
    assert!(keys_of(&copy, &bea).is_some());
    assert!(!copy.awaiting_pq_boxes(&bea.id));
    assert!(!log.awaiting_pq_boxes(&carlos.id));
}
