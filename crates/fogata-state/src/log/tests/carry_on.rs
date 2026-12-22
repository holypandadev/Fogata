//! A group nobody manages any more, continued by a member (see
//! [`GroupLog::new_log_to_continue`]).

use std::collections::BTreeSet;

use super::*;

/// Ana's group (Bea and Carlos in it, only Ana managing), with a room for Ana and Carlos.
fn one_manager() -> (GroupLog, Device, Device, Device, VoiceRoomId) {
    let (mut log, ana, bea, carlos) = two_managers();
    log.append(&ana.id, Body::SetManagers { first: Some(1) }, 5)
        .unwrap();
    log.raise_level(&ana.id, Level::Five, 6).unwrap();
    log.append(&ana.id, Body::SetIcon { icon: 3 }, 7).unwrap();
    let room = [9; 8];
    let body = Body::SetRoom {
        id: room,
        name: "Two".into(),
    };
    log.append(&ana.id, body, 8).unwrap();
    log.set_room_access(&ana.id, room, Some(vec![carlos.id.public_key()]), 9)
        .unwrap();
    (log, ana, bea, carlos, room)
}

/// Ana lost her device: Bea, no manager, continues the group without her. The new one has
/// Bea first and managing, Carlos, the icon and the rooms, and no key for Ana; the old one
/// has nothing new written in it.
#[test]
fn a_member_continues_a_group_whose_only_manager_is_gone() {
    let (log, ana, bea, carlos, room) = one_manager();
    let before = log.heads();
    let without = BTreeSet::from([ana.id.public_key()]);
    let new = (log.new_log_to_continue(&bea.id, "Again", &without, 100)).unwrap();
    assert_eq!(log.heads(), before);
    let state = new.state();
    assert_ne!(new.group_id(), log.group_id());
    assert_eq!(state.name, "Again");
    assert_eq!(state.ladder, [bea.id.public_key(), carlos.id.public_key()]);
    assert!(state.is_manager(&bea.id.public_key()));
    assert!(!state.is_manager(&carlos.id.public_key()));
    assert_eq!(state.icon, 3);
    assert_eq!(state.level, log.state().level);
    assert!(state.rooms.iter().any(|r| r.id == room && r.name == "Two"));
    assert!(!state.rules.only[&room].contains(&ana.id.public_key()));
    assert!(new.secrets(&ana.id).is_empty());
    assert_eq!(new.secrets(&carlos.id).len(), 1);
}

/// Who still manages goes on managing, whoever continues the group.
#[test]
fn the_managers_that_stay_go_on_managing() {
    let (log, ana, bea, carlos) = two_managers();
    let without = BTreeSet::from([ana.id.public_key()]);
    let state = (log.new_log_to_continue(&carlos.id, "Again", &without, 100))
        .unwrap()
        .state();
    assert_eq!(state.ladder, [carlos.id.public_key(), bea.id.public_key()]);
    assert!(state.is_manager(&bea.id.public_key()));
}

/// Only a member continues a group, without someone in it and never without itself.
#[test]
fn a_group_is_continued_by_a_member_and_without_someone_in_it() {
    let (log, ana, bea, _) = two_managers();
    let stranger = Device::new();
    let go = |by: &Device, without: &[&Device]| {
        let without = without.iter().map(|d| d.id.public_key()).collect();
        log.new_log_to_continue(&by.id, "Again", &without, 100)
    };
    assert!(go(&stranger, &[&ana]).is_err());
    assert!(go(&bea, &[&bea, &ana]).is_err());
    assert!(go(&bea, &[]).is_err());
    assert!(go(&bea, &[&stranger]).is_err());
    assert!(go(&bea, &[&ana]).is_ok());
}
