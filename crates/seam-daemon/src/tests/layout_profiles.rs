use super::*;

#[test]
fn upgrading_undocked_preserves_the_v3_arrangement_until_the_display_returns() {
    let dir = temp_config_dir("v3-undocked");
    let host = Uuid::from_u128(654);
    let builtin = display(1, 1280, 800);
    let docked = vec![
        builtin.clone(),
        DisplayInfo {
            primary: false,
            local_x: 1280,
            scale: 2.0,
            ..display(2, 1920, 1080)
        },
    ];
    let start = |ds| {
        let (mock, backend) = MockPlatform::with_os(Os::MacOs, ds);
        (
            mock,
            Engine::start_with_backend(dir.clone(), backend, loopback_start_opts(host, "Mac"))
                .unwrap(),
        )
    };
    let (_, engine) = start(docked.clone());
    engine.create_space("Dock", None).unwrap();
    let mut saved = engine.snapshot().layout;
    for p in &mut saved.placements {
        p.gx -= 245;
    }
    engine.set_layout(saved.clone()).unwrap();
    engine.shutdown();

    let path = crate::Config::file_path(&dir);
    let mut v3: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    v3.as_object_mut().unwrap().remove("layoutProfiles");
    std::fs::write(&path, serde_json::to_vec(&v3).unwrap()).unwrap();
    let (_, engine) = start(vec![builtin.clone()]);
    let mut single = engine.snapshot().layout;
    assert_eq!(single.placements.len(), 1);
    single.placements[0].gx = 100;
    engine.set_layout(single).unwrap();
    engine.shutdown();

    let (mock, engine) = start(vec![builtin]);
    mock.set_displays(docked);
    assert!(wait_until(Duration::from_secs(5), || {
        let snap = engine.snapshot();
        snap.layout.placements == saved.placements
            && snap.arrangement_notice == Some(crate::types::ArrangementNotice::Restored)
    }));
    assert!(mock.applied_arrangements().is_empty());
    engine.shutdown();
    assert!(crate::Config::load_or_create(&dir, None, None)
        .unwrap()
        .pending_v3_layout
        .is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn saved_scale_profiles_survive_restart_without_a_peer() {
    use crate::types::ArrangementNotice;
    let dir = temp_config_dir("profile-scale");
    let host = Uuid::from_u128(653);
    let normal = display(1, 1920, 1080);
    let scaled = DisplayInfo {
        scale: 2.0,
        ..normal.clone()
    };
    let (mock, backend) = MockPlatform::with_os(Os::Windows, vec![normal.clone()]);
    let engine =
        Engine::start_with_backend(dir.clone(), backend, loopback_start_opts(host, "PC")).unwrap();
    engine.create_space("Scale", None).unwrap();
    let mut layout = engine.snapshot().layout;
    layout.placements[0].gx = -245;
    engine.set_layout(layout).unwrap();
    mock.set_displays(vec![scaled.clone()]);
    assert!(wait_until(Duration::from_secs(3), || engine
        .snapshot()
        .arrangement_notice
        == Some(ArrangementNotice::Automatic)));
    let mut layout = engine.snapshot().layout;
    layout.placements[0].gx = 315;
    engine.set_layout(layout).unwrap();
    engine.shutdown();
    let (mock, backend) = MockPlatform::with_os(Os::Windows, vec![normal]);
    let engine =
        Engine::start_with_backend(dir.clone(), backend, loopback_start_opts(host, "PC")).unwrap();
    assert_eq!(engine.snapshot().layout.placements[0].gx, -245);
    assert_eq!(
        engine.snapshot().arrangement_notice,
        Some(ArrangementNotice::Restored)
    );
    mock.set_displays(vec![scaled]);
    assert!(wait_until(Duration::from_secs(3), || engine
        .snapshot()
        .layout
        .placements[0]
        .gx
        == 315));
    assert!(mock.applied_arrangements().is_empty());
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn dock_profile_restores_after_unplug_peer_restart_and_rejoin() {
    use crate::types::ArrangementNotice;
    let win_id = Uuid::from_u128(651);
    let mac_id = Uuid::from_u128(652);
    let win_dir = temp_config_dir("profile-win");
    let mac_dir = temp_config_dir("profile-mac");
    let builtin = display(10, 1280, 800);
    let external = DisplayInfo {
        primary: false,
        local_x: 1280,
        ..display(20, 1920, 1080)
    };
    let docked = vec![builtin.clone(), external.clone()];
    let (wm, wb) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let (mm, mb) = MockPlatform::with_os(Os::MacOs, docked.clone());
    let win =
        Engine::start_with_backend(win_dir.clone(), wb, loopback_start_opts(win_id, "PC")).unwrap();
    let mac =
        Engine::start_with_backend(mac_dir.clone(), mb, loopback_start_opts(mac_id, "MacBook"))
            .unwrap();
    let code = win.create_space("Dock", None).unwrap();
    mac.join_space_at(&code, None, &[win.listen_addr().unwrap()])
        .unwrap();
    let wait = Duration::from_secs(5);
    assert!(wait_until(wait, || win.snapshot().layout.placements.len()
        == 3
        && win.snapshot().layout == mac.snapshot().layout));
    // Mac must explicitly unlock its own arrangement locally (SEAM-08-02).
    mac.set_host_lock_arrangement(mac_id, false).unwrap();
    assert!(wait_until(wait, || !win.snapshot().layout.is_host_locked(mac_id)));
    let mut arrangement = win.snapshot().layout;
    for p in &mut arrangement.placements {
        (p.gx, p.gy) = match p.display_id {
            1 => (0, 0),
            20 => (1920, 0),
            10 => (1920, 1080),
            _ => unreachable!(),
        };
    }
    win.set_layout(arrangement.clone()).unwrap();
    let persisted = |dir: &std::path::Path| {
        crate::Config::load_or_create(dir, None, None)
            .unwrap()
            .layout_profiles
            .unwrap_or_default()
    };
    assert!(wait_until(wait, || persisted(&mac_dir)
        .iter()
        .any(|p| p.layout.placements == arrangement.placements)));
    assert_eq!(mm.applied_arrangements().len(), 1);
    assert!(wm.emit(CapturedEvent::Move {
        x: 1919.0,
        y: 350.0,
        dx: 8.0,
        dy: 0.0
    }));
    assert!(
        mm.wait_for_injected(wait, |evs| evs.contains(&InjectedEvent::MoveAbs {
            display_id: 20,
            x: 0.0,
            y: 350.0
        }))
    );
    mm.set_displays(vec![builtin.clone()]);
    assert!(wait_until(wait, || [&win, &mac].iter().all(|engine| {
        let snap = engine.snapshot();
        snap.arrangement_notice == Some(ArrangementNotice::Automatic)
            && snap.layout.placements.len() == 2
            && snap
                .layout
                .placements
                .iter()
                .any(|p| (p.display_id, p.gx, p.gy) == (10, 1920, 0))
            && seam_core::layout::layout_is_reachable(&snap.layout, 4)
    })));
    assert!(
        mm.wait_for_injected(wait, |evs| evs.contains(&InjectedEvent::MoveAbs {
            display_id: 10,
            x: 640.0,
            y: 400.0
        }))
    );
    mm.emit(CapturedEvent::Move {
        x: 640.0,
        y: 400.0,
        dx: 8.0,
        dy: 0.0,
    });
    assert!(mm.emit(CapturedEvent::Move {
        x: 0.0,
        y: 400.0,
        dx: -8.0,
        dy: 0.0
    }));
    assert!(wait_until(wait, || win.snapshot().active_host == win_id));
    mm.set_displays(docked.clone());
    assert!(wait_until(wait, || [&win, &mac].iter().all(|engine| {
        let snap = engine.snapshot();
        snap.layout.placements == arrangement.placements
            && snap.arrangement_notice == Some(ArrangementNotice::Restored)
    })));
    assert_eq!(mm.applied_arrangements().len(), 2);
    mac.shutdown();
    assert!(wait_until(wait, || win.snapshot().layout.placements.len() == 1));
    let (mm, mb) = MockPlatform::with_os(Os::MacOs, docked);
    let mac =
        Engine::start_with_backend(mac_dir.clone(), mb, loopback_start_opts(mac_id, "MacBook"))
            .unwrap();
    mac.connect_manual(&win.listen_addr().unwrap().to_string())
        .unwrap();
    assert!(wait_until(wait, || win.snapshot().layout.placements
        == arrangement.placements
        && mac.snapshot().layout.placements == arrangement.placements));
    assert_eq!(mm.applied_arrangements().len(), 1);
    let focused = win.snapshot().active_host;
    let remaining = if focused == win_id {
        wm.set_displays(Vec::new());
        mac_id
    } else {
        mm.set_displays(Vec::new());
        win_id
    };
    assert!(wait_until(wait, || [&win, &mac].iter().all(|engine| {
        let snap = engine.snapshot();
        snap.active_host == remaining && snap.layout.placements.iter().all(|p| p.host == remaining)
    })));
    mac.shutdown();
    win.shutdown();
    let _ = std::fs::remove_dir_all(win_dir);
    let _ = std::fs::remove_dir_all(mac_dir);
}

#[test]
fn remote_layout_cannot_unlock_local_arrangement_and_local_flows_work() {
    let win_id = Uuid::from_u128(661);
    let mac_id = Uuid::from_u128(662);
    let win_dir = temp_config_dir("lock-auth-win");
    let mac_dir = temp_config_dir("lock-auth-mac");
    let builtin = display(10, 1280, 800);
    let external = DisplayInfo {
        primary: false,
        local_x: 1280,
        ..display(20, 1920, 1080)
    };
    let (wm, wb) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let (mm, mb) = MockPlatform::with_os(Os::MacOs, vec![builtin, external]);
    let win =
        Engine::start_with_backend(win_dir.clone(), wb, loopback_start_opts(win_id, "PC")).unwrap();
    let mac =
        Engine::start_with_backend(mac_dir.clone(), mb, loopback_start_opts(mac_id, "MacBook"))
            .unwrap();
    let code = win.create_space("LockAuth", None).unwrap();
    mac.join_space_at(&code, None, &[win.listen_addr().unwrap()])
        .unwrap();
    let wait = Duration::from_secs(5);
    assert!(wait_until(wait, || win.snapshot().layout.placements.len() == 3
        && win.snapshot().layout == mac.snapshot().layout));
    assert!(mac.snapshot().local.lock_arrangement);

    // 1. Remote peer tries to unlock Mac and scramble Mac's internal display arrangement.
    let mut attack = win.snapshot().layout;
    attack.set_host_locked(mac_id, false);
    for p in &mut attack.placements {
        (p.gx, p.gy) = match p.display_id {
            1 => (0, 0),
            20 => (1920, 0),
            10 => (1920, 1080),
            _ => unreachable!(),
        };
    }
    let mut mac_events = mac.subscribe();
    win.set_layout(attack).unwrap();
    // Wait for Mac to reject the remote OS arrangement change and emit LayoutApplyError.
    let deadline = std::time::Instant::now() + wait;
    let mut got_err = false;
    while std::time::Instant::now() < deadline {
        match mac_events.try_recv() {
            Ok(crate::EngineEvent::LayoutApplyError { host, .. }) if host == mac_id => {
                got_err = true;
                break;
            }
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    assert!(got_err, "locked Mac must reject remote OS arrangement rewrite");
    assert!(
        mm.applied_arrangements().is_empty(),
        "locked Mac OS display arrangement must remain untouched"
    );
    assert!(
        mac.snapshot().local.lock_arrangement,
        "remote Layout must never clear local lock_arrangement"
    );

    // 2. Owner's normal flow with lock ON: Apply on Mac moving Windows to the right of Mac's block
    //    succeeds, updates shared layout, and leaves Mac's OS arrangement untouched.
    let mut rigid_move = mac.snapshot().layout;
    assert!(rigid_move.is_host_locked(mac_id));
    for p in &mut rigid_move.placements {
        (p.gx, p.gy) = match p.display_id {
            10 => (0, 0),
            20 => (1280, 0),
            1 => (3200, 0),
            _ => unreachable!(),
        };
    }
    mac.set_layout(rigid_move.clone()).unwrap();
    assert!(mm.applied_arrangements().is_empty());
    assert!(wait_until(wait, || win.snapshot().layout.placements == rigid_move.placements));

    // 3. Owner's normal flow with lock OFF on Mac: unlock locally and Apply rearranged Mac displays.
    let mut unlock_and_apply = mac.snapshot().layout;
    unlock_and_apply.set_host_locked(mac_id, false);
    for p in &mut unlock_and_apply.placements {
        (p.gx, p.gy) = match p.display_id {
            20 => (0, 0),
            10 => (0, 1080),
            1 => (1920, 0),
            _ => unreachable!(),
        };
    }
    mac.set_layout(unlock_and_apply.clone()).unwrap();
    assert!(!mac.snapshot().local.lock_arrangement);
    assert_eq!(mm.applied_arrangements().len(), 1);
    assert!(wait_until(wait, || win.snapshot().layout.placements == unlock_and_apply.placements));

    let _ = wm;
    mac.shutdown();
    win.shutdown();
    let _ = std::fs::remove_dir_all(win_dir);
    let _ = std::fs::remove_dir_all(mac_dir);
}
