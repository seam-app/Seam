//! What 0.8.5 changed about joining after the 0.8.4 security audit: the discovery tag
//! (SEAM-08-22), joining that closes by itself (SEAM-08-24) and the new code a removal makes
//! (SEAM-08-25). Real engines over loopback with mock devices.

use std::path::{Path, PathBuf};

use super::*;
use crate::{CodeAdvice, JoinsAutoClosed};
use seam_net::JoinError;

fn start(dir: &Path, seed: u128, name: &str, tune: impl FnOnce(&mut EngineStartOptions)) -> Engine {
    let os = if seed.is_multiple_of(2) { Os::MacOs } else { Os::Windows };
    let (_mock, backend) = MockPlatform::with_os(os, vec![display(seed as u32, 1920, 1080)]);
    let mut opts = loopback_start_opts(Uuid::from_u128(seed), name);
    // Most of these tests are not about the owner's limit on failed attempts.
    opts.ip_backoff.threshold = 10_000;
    tune(&mut opts);
    Engine::start_with_backend(dir.to_path_buf(), backend, opts).unwrap()
}

fn online(engine: &Engine, peer: u128) -> bool {
    engine
        .snapshot()
        .peers
        .iter()
        .any(|p| p.id == Uuid::from_u128(peer) && p.online)
}

fn cleanup(dirs: &[PathBuf]) {
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}

const WAIT: Duration = Duration::from_secs(5);

/// SEAM-08-22: the owner announces the slow short tag of its code and nothing that 0.8.4 and
/// older would recognise. Such a joiner finds no Space by code and still joins by address.
#[test]
fn an_older_joiner_cannot_find_the_owner_by_code_but_joins_by_address() {
    let dirs = [temp_config_dir("tag-owner"), temp_config_dir("tag-joiner")];
    let owner = start(&dirs[0], 9_301, "Owner", |_| {});
    let joiner = start(&dirs[1], 9_302, "Joiner", |_| {});
    let code = owner.create_space("Desk", None).unwrap();

    let advertised = owner.advertised_code_tag().expect("the owner advertises its code");
    assert_eq!(advertised, seam_net::compute_code_tag_hex(&code).unwrap());
    assert_eq!(advertised.len(), 8, "four bytes: too short to confirm a guessed code");
    let legacy = seam_net::legacy_code_tag_hex(&code).unwrap();
    assert!(!legacy.contains(&advertised) && advertised != legacy);

    // What a 0.8.4 joiner's browse looks for is the legacy tag; nothing carries it, so its
    // browse is empty and it reports that no Space has this code.
    assert!(owner.advertises_join_code(&code));
    let err = joiner
        .join_space_with_discovered(&code, None, Vec::new())
        .unwrap_err();
    assert_eq!(err, JoinError::SpaceNotFound);

    // "Connect by IP" needs no tag: the handshake is unchanged.
    joiner
        .join_space_at(&code, None, &[owner.listen_addr().unwrap()])
        .unwrap();
    assert!(wait_until(WAIT, || online(&owner, 9_302)));

    joiner.shutdown();
    owner.shutdown();
    cleanup(&dirs);
}

/// SEAM-08-22: four bytes can collide. Another Space with the same tag is one more candidate
/// that fails the handshake; the join still lands in the Space whose code was typed.
#[test]
fn another_space_with_the_same_tag_costs_one_failed_candidate() {
    let dirs = [
        temp_config_dir("collide-owner"),
        temp_config_dir("collide-other"),
        temp_config_dir("collide-joiner"),
    ];
    let owner = start(&dirs[0], 9_311, "Owner", |_| {});
    let other = start(&dirs[1], 9_313, "Other", |_| {});
    let joiner = start(&dirs[2], 9_312, "Joiner", |_| {});
    let code = owner.create_space("Desk", None).unwrap();
    other.create_space("Elsewhere", None).unwrap();
    let (owner_addr, other_addr) = (owner.listen_addr().unwrap(), other.listen_addr().unwrap());

    // The browse hands over both computers, the wrong one first.
    joiner
        .join_space_with_discovered(&code, None, vec![vec![other_addr], vec![owner_addr]])
        .unwrap();
    let space = joiner.snapshot().space.expect("joined");
    assert_eq!(space.name, "Desk");
    assert_eq!(space.owner_id, Uuid::from_u128(9_311));
    assert!(other.snapshot().space.unwrap().members.len() == 1);

    joiner.shutdown();
    other.shutdown();
    owner.shutdown();
    cleanup(&dirs);
}

/// SEAM-08-24: joining turns itself off when a computer joins, and says why.
#[test]
fn joining_closes_by_itself_after_a_computer_joins() {
    let dirs = [
        temp_config_dir("autoclose-owner"),
        temp_config_dir("autoclose-a"),
        temp_config_dir("autoclose-b"),
    ];
    let owner = start(&dirs[0], 9_321, "Owner", |o| o.auto_close_joins = true);
    let first = start(&dirs[1], 9_322, "First", |_| {});
    let second = start(&dirs[2], 9_324, "Second", |_| {});
    let code = owner.create_space("Desk", None).unwrap();
    let addr = owner.listen_addr().unwrap();
    assert!(owner.snapshot().space.unwrap().allow_joins);
    assert_eq!(owner.snapshot().joins_auto_closed, None);

    first.join_space_at(&code, None, &[addr]).unwrap();
    assert!(wait_until(WAIT, || !owner.snapshot().space.unwrap().allow_joins));
    assert_eq!(owner.snapshot().joins_auto_closed, Some(JoinsAutoClosed::Joined));
    // The computer that joined stays, and learns that joining is closed now.
    assert!(wait_until(WAIT, || online(&owner, 9_322)));
    assert!(wait_until(WAIT, || first
        .snapshot()
        .space
        .is_some_and(|s| !s.allow_joins)));

    // The next computer is turned away until the owner opens joining again.
    let err = second.join_space_at(&code, None, &[addr]).unwrap_err();
    assert_eq!(err, JoinError::JoinsClosed);
    owner.set_allow_joins(true).unwrap();
    assert_eq!(owner.snapshot().joins_auto_closed, None);
    second.join_space_at(&code, None, &[addr]).unwrap();
    assert!(wait_until(WAIT, || online(&owner, 9_324)));
    assert!(wait_until(WAIT, || !owner.snapshot().space.unwrap().allow_joins));

    second.shutdown();
    first.shutdown();
    owner.shutdown();
    cleanup(&dirs);
}

/// SEAM-08-24: joining that nobody used turns itself off after its time, also when it was
/// already open at start.
#[test]
fn joining_closes_by_itself_after_its_time() {
    let dirs = [temp_config_dir("deadline-owner"), temp_config_dir("deadline-joiner")];
    let tune = |o: &mut EngineStartOptions| {
        o.auto_close_joins = true;
        o.joins_open_for = Duration::from_millis(1500);
    };
    let owner = start(&dirs[0], 9_331, "Owner", tune);
    let joiner = start(&dirs[1], 9_332, "Joiner", |_| {});
    let code = owner.create_space("Desk", None).unwrap();

    assert!(owner.snapshot().space.unwrap().allow_joins);
    std::thread::sleep(Duration::from_millis(600));
    assert!(owner.snapshot().space.unwrap().allow_joins, "closed before its time");
    assert!(wait_until(WAIT, || !owner.snapshot().space.unwrap().allow_joins));
    assert_eq!(owner.snapshot().joins_auto_closed, Some(JoinsAutoClosed::Timeout));
    let err = joiner
        .join_space_at(&code, None, &[owner.listen_addr().unwrap()])
        .unwrap_err();
    assert_eq!(err, JoinError::JoinsClosed);

    // Opened again by the owner, it gets its whole time again; a restart with joining open
    // starts the time anew instead of leaving it open for good.
    owner.set_allow_joins(true).unwrap();
    owner.shutdown();
    let owner = start(&dirs[0], 9_331, "Owner", tune);
    assert!(owner.snapshot().space.unwrap().allow_joins);
    assert!(wait_until(WAIT, || !owner.snapshot().space.unwrap().allow_joins));

    joiner.shutdown();
    owner.shutdown();
    cleanup(&dirs);
}

/// SEAM-08-25: removing a computer makes a new join code with the same password. The removed
/// computer's code and password open nothing, also after joining is opened again; the other
/// members stay connected and the new code admits.
#[test]
fn removing_a_computer_makes_a_new_code_that_the_removed_one_does_not_know() {
    let dirs = [
        temp_config_dir("newcode-owner"),
        temp_config_dir("newcode-stays"),
        temp_config_dir("newcode-removed"),
    ];
    let owner = start(&dirs[0], 9_341, "Owner", |_| {});
    let stays = start(&dirs[1], 9_342, "Stays", |_| {});
    let removed = start(&dirs[2], 9_344, "Removed", |_| {});
    let password = Some("the password".to_string());
    let old_code = owner.create_space("Desk", password.clone()).unwrap();
    let addr = owner.listen_addr().unwrap();
    stays.join_space_at(&old_code, password.clone(), &[addr]).unwrap();
    removed.join_space_at(&old_code, password.clone(), &[addr]).unwrap();
    assert!(wait_until(WAIT, || online(&owner, 9_342) && online(&owner, 9_344)));

    owner.remove_member(Uuid::from_u128(9_344)).unwrap();
    let snap = owner.snapshot();
    let new_code = snap.space.as_ref().unwrap().code.clone();
    assert_ne!(new_code, old_code, "a removal must make a new join code");
    assert!(snap.joins_closed_by_removal);
    assert_eq!(snap.code_advice, None);
    assert!(snap.space.unwrap().has_password);
    assert_eq!(owner.space_password().unwrap().as_deref().map(String::as_str), Some("the password"));
    assert!(owner.advertises_join_code(&new_code) && !owner.advertises_join_code(&old_code));
    assert!(wait_until(WAIT, || removed.snapshot().space.is_none()));

    // The member that stays is not disturbed, and no longer shows the code it joined with.
    assert!(wait_until(WAIT, || stays
        .snapshot()
        .space
        .is_some_and(|s| s.members.len() == 2 && s.code.is_empty())));
    assert!(online(&owner, 9_342));

    // Old code and password: nothing, with joining closed and after it is opened again.
    let err = removed.join_space_at(&old_code, password.clone(), &[addr]).unwrap_err();
    assert_eq!(err, JoinError::WrongCredentials);
    owner.set_allow_joins(true).unwrap();
    let err = removed.join_space_at(&old_code, password.clone(), &[addr]).unwrap_err();
    assert_eq!(err, JoinError::WrongCredentials);
    assert_eq!(owner.snapshot().space.unwrap().members.len(), 2);

    // Given the new code by the owner, the same computer is welcome again.
    removed.join_space_at(&new_code, password, &[addr]).unwrap();
    assert!(wait_until(WAIT, || online(&owner, 9_344)));
    assert!(online(&owner, 9_342));

    removed.shutdown();
    stays.shutdown();
    owner.shutdown();
    cleanup(&dirs);
}

/// SEAM-08-25: without the stored password no new code can be made at removal. Joining then
/// cannot be opened with the old code: the owner is asked for a new one first.
#[test]
fn removal_without_the_stored_password_keeps_joining_closed_until_a_new_code() {
    let dirs = [temp_config_dir("nopw-owner"), temp_config_dir("nopw-removed")];
    let owner = start(&dirs[0], 9_351, "Owner", |_| {});
    let removed = start(&dirs[1], 9_352, "Removed", |_| {});
    let password = Some("the password".to_string());
    let old_code = owner.create_space("Desk", password.clone()).unwrap();
    removed
        .join_space_at(&old_code, password.clone(), &[owner.listen_addr().unwrap()])
        .unwrap();
    assert!(wait_until(WAIT, || online(&owner, 9_352)));

    // As with a password set by 0.8.2 or older, which this computer never stored.
    owner.forget_stored_password_for_test();
    let addr = owner.listen_addr().unwrap();
    assert_eq!(owner.space_password().unwrap(), None);

    owner.remove_member(Uuid::from_u128(9_352)).unwrap();
    let snap = owner.snapshot();
    assert_eq!(snap.space.as_ref().unwrap().code, old_code);
    assert_eq!(snap.code_advice, Some(CodeAdvice::Required));
    assert!(!snap.space.unwrap().allow_joins);
    assert!(wait_until(WAIT, || removed.snapshot().space.is_none()));

    // The old code must not open the Space again, and one click cannot make a new one.
    assert!(owner.set_allow_joins(true).is_err());
    assert!(!owner.snapshot().space.unwrap().allow_joins);
    assert!(owner.new_join_code().is_err());
    let err = removed.join_space_at(&old_code, password.clone(), &[addr]).unwrap_err();
    assert_eq!(err, JoinError::Removed);

    // Setting the password again stores it; then a new code can be made and joining opened.
    owner.change_password(password.clone()).unwrap();
    let new_code = owner.new_join_code().unwrap();
    assert_ne!(new_code, old_code);
    assert_eq!(owner.snapshot().code_advice, None);
    owner.set_allow_joins(true).unwrap();
    let err = removed.join_space_at(&old_code, password, &[addr]).unwrap_err();
    assert_eq!(err, JoinError::WrongCredentials);

    removed.shutdown();
    owner.shutdown();
    cleanup(&dirs);
}

/// SEAM-08-22: the owner of a Space made by 0.8.4 or older is advised, once and without any
/// block, to make a new code. One step does it, keeps the password and disconnects nobody.
#[test]
fn an_owner_of_an_older_space_is_advised_to_make_a_new_code_and_members_stay() {
    let dirs = [temp_config_dir("advice-owner"), temp_config_dir("advice-member")];
    let owner = start(&dirs[0], 9_361, "Owner", |_| {});
    let member = start(&dirs[1], 9_362, "Member", |_| {});
    let password = Some("the password".to_string());
    let old_code = owner.create_space("Desk", password.clone()).unwrap();
    // A Space made by this version needs no advice.
    assert_eq!(owner.snapshot().code_advice, None);
    member
        .join_space_at(&old_code, password.clone(), &[owner.listen_addr().unwrap()])
        .unwrap();
    assert!(wait_until(WAIT, || online(&owner, 9_362)));
    assert_eq!(member.snapshot().code_advice, None);

    // The same Space as an older version saved it: its file has no `codeUnexposed`.
    owner.shutdown();
    let path = dirs[0].join("config.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(config["space"]["codeUnexposed"], true);
    config["space"].as_object_mut().unwrap().remove("codeUnexposed");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let saved = crate::snapshot_from_config(&dirs[0]).unwrap();
    assert_eq!(saved.code_advice, Some(CodeAdvice::Recommended));

    let owner = start(&dirs[0], 9_361, "Owner", |_| {});
    assert_eq!(owner.snapshot().code_advice, Some(CodeAdvice::Recommended));
    // Nothing is blocked, and the old tag is not announced even for the old code.
    assert_eq!(owner.snapshot().space.unwrap().code, old_code);
    assert_eq!(
        owner.advertised_code_tag(),
        Some(seam_net::compute_code_tag_hex(&old_code).unwrap())
    );
    // Loopback has no discovery and the restarted owner has a new port: point the member at it.
    member
        .connect_manual(&owner.listen_addr().unwrap().to_string())
        .unwrap();
    assert!(wait_until(WAIT, || online(&owner, 9_362)));
    // The password is not in this run's in-memory store, as after an update from 0.8.2.
    owner.change_password(password.clone()).unwrap();

    let new_code = owner.new_join_code().unwrap();
    assert_ne!(new_code, old_code);
    let snap = owner.snapshot();
    assert_eq!(snap.code_advice, None);
    assert!(snap.space.as_ref().unwrap().has_password);
    assert_eq!(snap.space.unwrap().members.len(), 2);
    // The member was not disconnected by the new code.
    std::thread::sleep(Duration::from_millis(700));
    assert!(online(&owner, 9_362) && online(&member, 9_361));
    assert!(wait_until(WAIT, || member
        .snapshot()
        .space
        .is_some_and(|s| s.code.is_empty())));

    // The advice does not come back after a restart.
    owner.shutdown();
    let owner = start(&dirs[0], 9_361, "Owner", |_| {});
    assert_eq!(owner.snapshot().code_advice, None);

    member.shutdown();
    owner.shutdown();
    cleanup(&dirs);
}

/// The advice can be dismissed, and stays dismissed.
#[test]
fn the_new_code_advice_can_be_dismissed() {
    let dir = temp_config_dir("advice-dismiss");
    let owner = start(&dir, 9_371, "Owner", |_| {});
    let code = owner.create_space("Desk", None).unwrap();
    owner.shutdown();
    let path = dir.join("config.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["space"].as_object_mut().unwrap().remove("codeUnexposed");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let owner = start(&dir, 9_371, "Owner", |_| {});
    assert_eq!(owner.snapshot().code_advice, Some(CodeAdvice::Recommended));
    owner.dismiss_code_advice();
    assert_eq!(owner.snapshot().code_advice, None);
    assert_eq!(owner.snapshot().space.unwrap().code, code);
    owner.shutdown();
    let owner = start(&dir, 9_371, "Owner", |_| {});
    assert_eq!(owner.snapshot().code_advice, None);
    owner.shutdown();
    cleanup(&[dir]);
}
