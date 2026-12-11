//! The owner can look up the Space password; nobody else can, and it never leaves through a
//! snapshot or the config file. Real engines over loopback with mock devices and the in-memory
//! password vault, so nothing is written to the OS store. All passwords here are fixtures.

use super::*;

const PASSWORD: &str = "fixture-pass-7391";

fn engine(label: &str, seed: u128, name: &str) -> (Engine, std::path::PathBuf) {
    let dir = temp_config_dir(label);
    let (_mock, backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let engine =
        Engine::start_with_backend(dir.clone(), backend, loopback_start_opts(Uuid::from_u128(seed), name))
            .unwrap();
    (engine, dir)
}

fn shown(engine: &Engine) -> Option<String> {
    engine.space_password().unwrap().map(|p| p.to_string())
}

#[test]
fn the_owner_sees_the_current_password_and_it_follows_every_change() {
    let (owner, dir) = engine("pw-owner", 9_400, "Owner");
    assert!(owner.space_password().is_err(), "no Space, no password");

    owner.create_space("Desk", Some(PASSWORD.to_string())).unwrap();
    assert_eq!(shown(&owner).as_deref(), Some(PASSWORD));

    owner.change_password(Some("fixture-second".to_string())).unwrap();
    assert_eq!(shown(&owner).as_deref(), Some("fixture-second"));

    owner.regenerate_code(Some("fixture-third".to_string())).unwrap();
    assert_eq!(shown(&owner).as_deref(), Some("fixture-third"));

    // Password turned off: nothing to show, and the old one is forgotten.
    owner.change_password(None).unwrap();
    assert_eq!(shown(&owner), None);
    assert!(!owner.snapshot().space.unwrap().has_password);

    owner.change_password(Some(PASSWORD.to_string())).unwrap();
    owner.leave_space();
    assert!(owner.space_password().is_err());
    // A new Space without a password must not show the old Space's password.
    owner.create_space("Desk", None).unwrap();
    assert_eq!(shown(&owner), None);

    owner.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_password_is_in_no_snapshot_and_not_in_the_config_file() {
    let (owner, owner_dir) = engine("pw-leak-owner", 9_410, "Owner");
    let (member, member_dir) = engine("pw-leak-member", 9_411, "Member");
    let code = owner.create_space("Desk", Some(PASSWORD.to_string())).unwrap();
    member
        .join_space_at(&code, Some(PASSWORD.to_string()), &[owner.listen_addr().unwrap()])
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        member.snapshot().peers.iter().any(|p| p.online)
    }));

    for (who, engine, dir) in [("owner", &owner, &owner_dir), ("member", &member, &member_dir)] {
        let snapshot = serde_json::to_string(&engine.snapshot()).unwrap();
        assert!(!snapshot.contains(PASSWORD), "{who} snapshot");
        // Let the debounced writer finish, then read this test's own temporary config.
        std::thread::sleep(Duration::from_millis(400));
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let bytes = std::fs::read(&path).unwrap();
                let needle = PASSWORD.as_bytes();
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle),
                    "{who}: a file in the config directory contains the password"
                );
            }
        }
    }

    owner.shutdown();
    member.shutdown();
    let _ = std::fs::remove_dir_all(owner_dir);
    let _ = std::fs::remove_dir_all(member_dir);
}

#[test]
fn a_member_cannot_get_the_password_even_though_it_typed_it() {
    let (owner, owner_dir) = engine("pw-member-owner", 9_420, "Owner");
    let (member, member_dir) = engine("pw-member", 9_421, "Member");
    let code = owner.create_space("Desk", Some(PASSWORD.to_string())).unwrap();
    member
        .join_space_at(&code, Some(PASSWORD.to_string()), &[owner.listen_addr().unwrap()])
        .unwrap();

    let err = member.space_password().unwrap_err().to_string();
    assert!(err.contains("Only the computer that created the space"), "{err}");
    assert!(!err.contains(PASSWORD));
    assert_eq!(shown(&owner).as_deref(), Some(PASSWORD));

    // A computer that owned a Space with a password and then joined another one keeps nothing.
    owner.leave_space();
    let code = member_owned_space(&member);
    owner.join_space_at(&code, None, &[member.listen_addr().unwrap()]).unwrap();
    assert!(owner.space_password().is_err());

    owner.shutdown();
    member.shutdown();
    let _ = std::fs::remove_dir_all(owner_dir);
    let _ = std::fs::remove_dir_all(member_dir);
}

fn member_owned_space(engine: &Engine) -> String {
    engine.leave_space();
    engine.create_space("Other", None).unwrap()
}

#[test]
fn a_password_set_before_it_was_kept_is_reported_as_not_available() {
    // After a restart the in-memory vault is empty, which is what an owner who set the password
    // on 0.8.2 has: the Space has a password, and there is nothing to show.
    let dir = temp_config_dir("pw-restart");
    let start = || {
        let (_mock, backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        Engine::start_with_backend(
            dir.clone(),
            backend,
            loopback_start_opts(Uuid::from_u128(9_430), "Owner"),
        )
        .unwrap()
    };
    let owner = start();
    owner.create_space("Desk", Some(PASSWORD.to_string())).unwrap();
    owner.shutdown();
    drop(owner);

    let owner = start();
    assert!(owner.snapshot().space.unwrap().has_password);
    assert_eq!(shown(&owner), None);
    // Setting it again makes it visible.
    owner.change_password(Some(PASSWORD.to_string())).unwrap();
    assert_eq!(shown(&owner).as_deref(), Some(PASSWORD));
    owner.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
