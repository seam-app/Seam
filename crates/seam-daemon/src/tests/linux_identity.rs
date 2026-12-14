//! A Linux computer in a Space: `Os::Windows` in every protocol-8 message, Linux in the
//! interface of computers that understand its platform beacon, remembered across a restart.
//! Why the wire cannot say it: `seam-proto/tests/linux_identity.rs`.

use super::*;
use seam_proto::Platform;

const WAIT: Duration = Duration::from_secs(5);

fn config_json(dir: &std::path::Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(dir.join("config.json")).unwrap()).unwrap()
}

#[test]
fn a_linux_computer_is_windows_on_the_wire_and_linux_in_the_interface() {
    let win_dir = temp_config_dir("linux-id-win");
    let linux_dir = temp_config_dir("linux-id-linux");
    let win_id = Uuid::from_u128(901);
    let linux_id = Uuid::from_u128(902);

    let start_win = || {
        let (_, backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        Engine::start_with_backend(win_dir.clone(), backend, loopback_start_opts(win_id, "WinPC"))
            .unwrap()
    };
    let (_linux_h, linux_backend) =
        MockPlatform::with_platform(Platform::Linux, vec![display(2, 1920, 1080)]);
    assert_eq!(linux_backend.os, Os::Windows, "what its messages say");
    let win = start_win();
    let linux = Engine::start_with_backend(
        linux_dir.clone(),
        linux_backend,
        loopback_start_opts(linux_id, "Tux"),
    )
    .unwrap();

    let code = win.create_space("Mixed", None).unwrap();
    linux.join_space_at(&code, None, &[win.listen_addr().unwrap()]).unwrap();

    // The Windows computer shows the Linux one as Linux once its beacon has arrived.
    assert!(wait_until(WAIT, || win
        .snapshot()
        .peers
        .iter()
        .any(|p| p.id == linux_id && p.online && p.os == Platform::Linux)));
    let snap = win.snapshot();
    let member = |snap: &crate::Snapshot, id| {
        snap.space.as_ref().unwrap().members.iter().find(|m| m.host_id == id).unwrap().os
    };
    assert_eq!(member(&snap, linux_id), Platform::Linux);
    assert_eq!(member(&snap, win_id), Platform::Windows);
    assert_eq!(snap.local.os, Platform::Windows);
    let json = serde_json::to_value(&snap).unwrap();
    assert_eq!(json["peers"][0]["os"], serde_json::json!("Linux"));
    assert_eq!(json["local"]["os"], serde_json::json!("Windows"));

    // The Linux computer knows what it is, and what the other one is.
    let own = linux.snapshot();
    assert_eq!(own.local.os, Platform::Linux);
    assert_eq!(member(&own, linux_id), Platform::Linux);
    assert_eq!(member(&own, win_id), Platform::Windows);
    assert!(own.peers.iter().any(|p| p.id == win_id && p.os == Platform::Windows));

    // What was signed and sent says Windows: the member list every 0.8 computer must decode.
    let signed_linux = || {
        config_json(&win_dir)["space"]["spaceState"]["members"]
            .as_array()
            .and_then(|members| {
                members.iter().find(|m| m["hostId"] == serde_json::json!(linux_id.to_string())).cloned()
            })
    };
    assert!(wait_until(WAIT, || signed_linux().is_some()), "the Linux computer is a saved member");
    assert_eq!(signed_linux().unwrap()["os"], serde_json::json!("Windows"));

    // Saved peers keep the wire value where older versions look, and the platform beside it.
    assert!(wait_until(WAIT, || {
        config_json(&win_dir)["knownPeers"].as_array().is_some_and(|peers| {
            peers.iter().any(|p| {
                p["id"] == serde_json::json!(linux_id.to_string())
                    && p["os"] == serde_json::json!("Windows")
                    && p["platform"] == serde_json::json!("Linux")
            })
        })
    }));

    // After a restart the Linux computer is offline and still shown as Linux.
    linux.shutdown();
    win.shutdown();
    let win = start_win();
    let offline = win.snapshot();
    let peer = offline.peers.iter().find(|p| p.id == linux_id).expect("remembered");
    assert!(!peer.online);
    assert_eq!(peer.os, Platform::Linux);
    assert_eq!(member(&offline, linux_id), Platform::Linux);
    win.shutdown();

    // Read from the saved file alone, with no engine running (`seam-cli status`): the list of
    // members says Linux as the list of computers does, not the wire value it is signed with.
    let saved = crate::snapshot_from_config(&win_dir).unwrap();
    assert_eq!(saved.peers.iter().find(|p| p.id == linux_id).expect("remembered").os, Platform::Linux);
    assert_eq!(member(&saved, linux_id), Platform::Linux);
    assert_eq!(member(&saved, win_id), crate::config::current_platform());
    assert_eq!(saved.local.os, crate::config::current_platform());
}

/// Windows and macOS computers send no platform beacon and their saved entries gain no field,
/// so nothing changes between them, and a `config.json` written now reads as before.
#[test]
fn computers_the_wire_can_name_announce_nothing_new() {
    let win_dir = temp_config_dir("linux-id-plain-win");
    let mac_dir = temp_config_dir("linux-id-plain-mac");
    let win_id = Uuid::from_u128(911);
    let mac_id = Uuid::from_u128(912);
    let (_, win_backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let (_, mac_backend) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);
    let win =
        Engine::start_with_backend(win_dir.clone(), win_backend, loopback_start_opts(win_id, "WinPC"))
            .unwrap();
    let mac =
        Engine::start_with_backend(mac_dir.clone(), mac_backend, loopback_start_opts(mac_id, "MacBook"))
            .unwrap();
    let code = win.create_space("Plain", None).unwrap();
    mac.join_space_at(&code, None, &[win.listen_addr().unwrap()]).unwrap();
    assert!(wait_until(WAIT, || win.snapshot().peers.iter().any(|p| p.id == mac_id && p.online)
        && mac.snapshot().peers.iter().any(|p| p.id == win_id && p.online)));

    assert_eq!(win.snapshot().peers[0].os, Platform::MacOs);
    assert_eq!(mac.snapshot().peers[0].os, Platform::Windows);
    assert_eq!(mac.snapshot().local.os, Platform::MacOs);
    assert!(wait_until(WAIT, || config_json(&win_dir)["knownPeers"]
        .as_array()
        .is_some_and(|peers| !peers.is_empty())));
    // Long enough for a beacon to have been saved, had one been sent.
    std::thread::sleep(Duration::from_millis(1500));
    let saved = &config_json(&win_dir)["knownPeers"][0];
    assert_eq!(saved["os"], serde_json::json!("MacOs"));
    assert!(saved.get("platform").is_none(), "no new field for a computer the wire names");

    win.shutdown();
    mac.shutdown();
}

/// A Linux session that cannot read its own mouse and keyboard (Wayland today): the others drive
/// it, it never takes their cursor away, and its interface says so in the backend's own words.
#[test]
fn a_linux_session_without_capture_is_driven_and_never_grabs() {
    const NOTE: &str = "the session's own explanation";
    let win_id = Uuid::from_u128(911);
    let linux_id = Uuid::from_u128(912);
    let (win_mock, win_backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let (linux_mock, mut linux_backend) = MockPlatform::with_permissions_and_capture(
        Os::Windows,
        vec![display(2, 1920, 1080)],
        None,
        seam_platform::PermissionStatus {
            accessibility: true,
            input_monitoring: false,
            elevated: false,
            note: Some(NOTE.into()),
        },
        true,
    );
    linux_backend.platform = Platform::Linux;
    let win = Engine::start_with_backend(
        temp_config_dir("linux-rx-win"),
        win_backend,
        loopback_start_opts(win_id, "WinPC"),
    )
    .unwrap();
    let linux = Engine::start_with_backend(
        temp_config_dir("linux-rx-linux"),
        linux_backend,
        loopback_start_opts(linux_id, "Tux"),
    )
    .unwrap();

    let permissions = linux.snapshot().permissions;
    assert!(!permissions.capture_active && !permissions.needs_restart);
    assert_eq!(permissions.note.as_deref(), Some(NOTE));
    assert!(permissions.accessibility && !permissions.input_monitoring);

    let code = win.create_space("Mixed", None).unwrap();
    linux.join_space_at(&code, None, &[win.listen_addr().unwrap()]).unwrap();
    assert!(wait_until(WAIT, || win.snapshot().layout.placements.len() == 2));
    let mut layout = win.snapshot().layout;
    for placement in &mut layout.placements {
        placement.gx = if placement.host == linux_id { 1920 } else { 0 };
        placement.gy = 0;
    }
    win.set_layout(layout).unwrap();
    assert!(wait_until(WAIT, || win.snapshot().layout == linux.snapshot().layout));

    // The Windows computer's mouse crosses to the Linux one and its keyboard follows.
    assert!(wait_until(WAIT, || win_mock.emit(CapturedEvent::Move { x: 1919.0, y: 400.0, dx: 5.0, dy: 0.0 })));
    assert!(linux_mock.wait_for_injected(WAIT, |events| events
        .iter()
        .any(|e| matches!(e, InjectedEvent::MoveAbs { x, y, .. } if *x == 0.0 && *y == 400.0))));
    assert!(win_mock.wait_for_grab(true, WAIT));
    assert!(win_mock.emit(CapturedEvent::Key { usage: hid::KEY_A, down: true }));
    assert!(win_mock.emit(CapturedEvent::Key { usage: hid::KEY_A, down: false }));
    assert!(linux_mock.wait_for_injected(WAIT, |events| events
        .iter()
        .any(|e| matches!(e, InjectedEvent::Key { usage, down: false } if *usage == hid::KEY_A))));

    // And back again over the same edge.
    assert!(wait_until(WAIT, || win.snapshot().active_host == linux_id && linux.snapshot().active_host == linux_id));
    assert!(win_mock.emit(CapturedEvent::Move { x: 960.0, y: 540.0, dx: 120.0, dy: 30.0 }));
    assert!(
        linux_mock.wait_for_injected(WAIT, |events| events.contains(&InjectedEvent::MoveRel { dx: 120.0, dy: 30.0 })),
        "motion reaches the Linux computer: {:?}",
        linux_mock.injected()
    );
    linux_mock.clear_injected();
    assert!(win_mock.emit(CapturedEvent::Move { x: 960.0, y: 540.0, dx: -150.0, dy: 0.0 }));
    assert!(
        win_mock.wait_for_grab(false, WAIT),
        "the cursor returns to the Windows computer; Linux injected {:?}, focus {:?}",
        linux_mock.injected(),
        win.snapshot().active_host
    );

    assert_eq!(linux_mock.grab_true_calls(), 0, "a session that cannot capture never grabs");
    assert!(!linux.snapshot().permissions.capture_active);
}

#[test]
fn a_linux_computer_does_not_write_pointer_overlay_log() {
    let linux_dir = temp_config_dir("linux-no-overlay-linux");
    let win_dir = temp_config_dir("linux-no-overlay-win");
    let linux_id = Uuid::from_u128(921);
    let win_id = Uuid::from_u128(922);

    let (linux_mock, linux_backend) =
        MockPlatform::with_platform(Platform::Linux, vec![display(1, 1920, 1080)]);
    let (_, win_backend) = MockPlatform::with_os(Os::Windows, vec![display(2, 1920, 1080)]);
    let opts = |id, name| EngineStartOptions {
        permission_poll_interval: Duration::from_millis(60),
        ..loopback_start_opts(id, name)
    };
    let linux = Engine::start_with_backend(linux_dir.clone(), linux_backend, opts(linux_id, "Tux"))
        .unwrap();
    let win = Engine::start_with_backend(win_dir.clone(), win_backend, opts(win_id, "WinPC"))
        .unwrap();

    // Linux creates the Space and holds the cursor while Windows connects.
    let code = linux.create_space("Mixed", None).unwrap();
    win.join_space_at(&code, None, &[linux.listen_addr().unwrap()])
        .unwrap();
    assert!(wait_until(WAIT, || linux_mock.pointer_overlay_armed()));
    // Shut down to flush any pending overlay log rows to disk.
    linux.shutdown();
    win.shutdown();

    assert!(
        !linux_dir.join(crate::overlay_diagnostics::FILE_NAME).exists(),
        "Linux has no pointer overlay and must not write pointer-overlay.tsv"
    );
}
