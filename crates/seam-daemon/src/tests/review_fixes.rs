use super::*;

#[test]
fn background_reconnect_to_an_offline_computer_raises_no_error_events() {
    let owner_id = Uuid::from_u128(801);
    let member_id = Uuid::from_u128(802);
    let owner_dir = temp_config_dir("rev03-owner");
    let member_dir = temp_config_dir("rev03-member");
    let (_om, ob) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let (_mm, mb) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);
    let owner =
        Engine::start_with_backend(owner_dir.clone(), ob, loopback_start_opts(owner_id, "Owner"))
            .unwrap();
    let member = Engine::start_with_backend(
        member_dir.clone(),
        mb,
        loopback_start_opts(member_id, "Member"),
    )
    .unwrap();

    let code = owner.create_space("Quiet", None).unwrap();
    let owner_addr = owner.listen_addr().unwrap();
    member.join_space_at(&code, None, &[owner_addr]).unwrap();
    let wait = Duration::from_secs(5);
    assert!(wait_until(wait, || {
        member.snapshot().peers.iter().any(|p| p.id == owner_id && p.online)
    }));

    // The owner goes away. The member keeps redialling its address in the background.
    owner.shutdown();
    assert!(wait_until(wait, || {
        member.snapshot().peers.iter().all(|p| !p.online)
    }));
    let mut events = member.subscribe();
    std::thread::sleep(Duration::from_millis(1500));
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, crate::EngineEvent::Error(_)),
            "a background redial must stay quiet, got {event:?}"
        );
    }

    // An explicit "Connect by IP" still reports its failure, once, as the call's result.
    let err = member.connect_manual(&owner_addr.to_string()).unwrap_err();
    assert!(err.to_string().starts_with("Can't reach address"));

    member.shutdown();
    let _ = std::fs::remove_dir_all(owner_dir);
    let _ = std::fs::remove_dir_all(member_dir);
}

/// Review item: "the emergency hotkey does nothing on a computer that is being controlled".
/// The platform hooks only act on the chord themselves while local input is grabbed, but in every
/// other state they pass the keys to the engine, and the focus session detects the chord there.
#[test]
fn emergency_hotkey_on_the_controlled_computer_reaches_the_session() {
    let a_id = Uuid::from_u128(811_001);
    let b_id = Uuid::from_u128(811_002);
    let a_dir = temp_config_dir("rev04-a");
    let b_dir = temp_config_dir("rev04-b");
    let (mock_a, ab) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let (mock_b, bb) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);
    let a = Engine::start_with_backend(a_dir.clone(), ab, loopback_start_opts(a_id, "A")).unwrap();
    let b = Engine::start_with_backend(b_dir.clone(), bb, loopback_start_opts(b_id, "B")).unwrap();
    let code = a.create_space("Hotkey", None).unwrap();
    b.join_space_at(&code, None, &[a.listen_addr().unwrap()]).unwrap();
    let wait = Duration::from_secs(5);
    assert!(wait_until(wait, || {
        a.snapshot().active_host == a_id && b.snapshot().active_host == a_id && mock_b.is_grabbed()
    }));

    a.set_layout(seam_core::Layout::new(
        10,
        a_id,
        vec![
            seam_core::Placement { host: a_id, display_id: 1, gx: 0, gy: 0, w: 1920, h: 1080 },
            seam_core::Placement { host: b_id, display_id: 2, gx: 1920, gy: 0, w: 1440, h: 900 },
        ],
    ))
    .unwrap();
    assert!(wait_until(wait, || b.snapshot().layout.version >= 11));

    // A's mouse crosses to B: B is now controlled from A and its own input is not grabbed.
    let _ = mock_a.emit(CapturedEvent::Move {
        x: 1800.0,
        y: 400.0,
        dx: -20.0,
        dy: 0.0,
    });
    assert!(mock_a.emit(CapturedEvent::Move {
        x: 1919.0,
        y: 400.0,
        dx: 8.0,
        dy: 0.0,
    }));
    assert!(mock_b.wait_for_grab(false, wait));
    assert!(wait_until(wait, || b.snapshot().active_host == b_id));

    // A plain Esc on B stays an ordinary local key.
    assert!(!mock_b.emit(CapturedEvent::Key { usage: hid::KEY_ESCAPE, down: true }));
    assert!(!mock_b.emit(CapturedEvent::Key { usage: hid::KEY_ESCAPE, down: false }));

    // Ctrl+Alt+Shift+Esc typed on B's own keyboard: the modifiers pass through locally, the Esc
    // is consumed by the emergency release.
    for usage in [hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_LEFT_SHIFT] {
        assert!(!mock_b.emit(CapturedEvent::Key { usage, down: true }));
    }
    assert!(
        mock_b.emit(CapturedEvent::Key { usage: hid::KEY_ESCAPE, down: true }),
        "the chord must be recognised while this computer is controlled remotely"
    );
    assert!(!mock_b.is_grabbed());
    assert_eq!(b.snapshot().active_host, b_id);

    b.shutdown();
    a.shutdown();
    let _ = std::fs::remove_dir_all(a_dir);
    let _ = std::fs::remove_dir_all(b_dir);
}

#[test]
fn failed_network_start_is_visible_and_leaves_no_saved_space() {
    let dir = temp_config_dir("rev07");
    let id = Uuid::from_u128(807);
    let localhost = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let probe = std::net::TcpListener::bind((localhost, 0)).unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let opts = || {
        let mut opts = loopback_start_opts(id, "Solo");
        opts.bind_addr = Some(SocketAddr::new(localhost, port));
        opts
    };
    let start = || {
        let (_mock, backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        Engine::start_with_backend(dir.clone(), backend, opts()).unwrap()
    };

    let engine = start();
    engine.create_space("Solo", None).unwrap();
    assert!(engine.snapshot().network_error.is_none());
    engine.shutdown();
    drop(engine);

    // Something else now holds the port, as a second copy of Seam would.
    let mut blocker = None;
    assert!(wait_until(Duration::from_secs(5), || {
        blocker = std::net::TcpListener::bind((localhost, port)).ok();
        blocker.is_some()
    }));

    // Restoring the saved Space fails. Nobody is subscribed yet, so the snapshot must carry it.
    let engine = start();
    let snap = engine.snapshot();
    assert!(snap.space.is_some());
    let error = snap.network_error.expect("the failed start must be in the snapshot");
    assert!(error.starts_with("Failed to start network"), "{error}");

    // Leaving clears it. A create that cannot start its network leaves no Space behind.
    engine.leave_space();
    assert!(engine.snapshot().network_error.is_none());
    // The reason is said in plain words, not as an operating system error.
    let error = engine.create_space("Again", None).unwrap_err().to_string();
    assert!(error.starts_with("Another program is using Seam's network port."), "{error}");
    assert!(engine.snapshot().space.is_none());
    let saved = crate::config::Config::load_or_create(&dir, None, None).unwrap();
    assert!(saved.space.is_none(), "a failed create must not stay in config.json");

    // Once the port is free the same engine can create a Space.
    drop(blocker);
    engine.create_space("Third", None).unwrap();
    assert!(engine.snapshot().space.is_some());
    assert!(engine.snapshot().network_error.is_none());

    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
