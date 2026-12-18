use super::*;
use seam_platform::InputBlock;

const WAIT: Duration = Duration::from_secs(5);

#[test]
fn combine_devices_click_on_windows_after_restart_routes_mac_keyboard_to_windows() {
    let win_dir = temp_config_dir("combine-restart-win");
    let mac_dir = temp_config_dir("combine-restart-mac");
    let win_id = Uuid::from_u128(811);
    let mac_id = Uuid::from_u128(812);

    let start_win = || {
        let (handle, backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let engine = Engine::start_with_backend(
            win_dir.clone(),
            backend,
            loopback_start_opts(win_id, "WinPC"),
        )
        .unwrap();
        (handle, engine)
    };
    let start_mac = || {
        let (handle, backend) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);
        let engine = Engine::start_with_backend(
            mac_dir.clone(),
            backend,
            loopback_start_opts(mac_id, "MacBook"),
        )
        .unwrap();
        (handle, engine)
    };

    // 1. Pair Windows and Mac into a saved Space (Combine devices defaults to true).
    let (_win_h, win) = start_win();
    let (_mac_h, mac) = start_mac();
    let code = win.create_space("CombineRestart", None).unwrap();
    let addr = win.listen_addr().unwrap();
    mac.join_space_at(&code, None, &[addr]).unwrap();
    assert!(wait_until(WAIT, || win
        .snapshot()
        .peers
        .iter()
        .any(|p| p.id == mac_id && p.online)
        && mac
            .snapshot()
            .peers
            .iter()
            .any(|p| p.id == win_id && p.online)));
    win.shutdown();
    mac.shutdown();

    // 2. Restart both computers from the saved Space: each keeps its own devices.
    let (win_h, win) = start_win();
    let (mac_h, mac) = start_mac();
    let win_addr = win.listen_addr().unwrap();
    mac.connect_manual(&win_addr.to_string()).unwrap();
    assert!(wait_until(WAIT, || win
        .snapshot()
        .peers
        .iter()
        .any(|p| p.id == mac_id
            && p.online
            && p.input_status == seam_proto::InputAvailability::Available)
        && mac
            .snapshot()
            .peers
            .iter()
            .any(|p| p.id == win_id
                && p.online
                && p.input_status == seam_proto::InputAvailability::Available)));

    // 0.7 rule must survive: immediately after restart, Mac's own keyboard stays local.
    assert!(!win_h.is_grabbed());
    assert!(!mac_h.is_grabbed());
    assert!(!mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_Q,
        down: true,
    }));
    assert!(!mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_Q,
        down: false,
    }));
    assert!(win_h.injected().is_empty());

    // 3. Owner clicks a text field on Windows using the Windows-attached mouse.
    assert!(!win_h.emit(CapturedEvent::Button {
        button: Button::Left,
        down: true,
    }));
    assert!(!win_h.emit(CapturedEvent::Button {
        button: Button::Left,
        down: false,
    }));

    // Mac must grab and route subsequent MacBook typing to Windows.
    assert!(
        mac_h.wait_for_grab(true, WAIT),
        "MacBook must grab after Windows click with Combine devices on"
    );
    assert!(wait_until(WAIT, || win.snapshot().active_host == win_id
        && mac.snapshot().active_host == win_id));
    assert!(!win_h.is_grabbed());

    assert!(mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_H,
        down: true,
    }));
    assert!(mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_H,
        down: false,
    }));
    assert!(
        win_h.wait_for_injected(WAIT, |events| {
            events.contains(&InjectedEvent::Key {
                usage: hid::KEY_H,
                down: true,
            }) && events.contains(&InjectedEvent::Key {
                usage: hid::KEY_H,
                down: false,
            })
        }),
        "MacBook typing must be injected on Windows"
    );

    win.shutdown();
    mac.shutdown();
    let _ = std::fs::remove_dir_all(win_dir);
    let _ = std::fs::remove_dir_all(mac_dir);
}

#[test]
fn combine_devices_click_on_windows_after_mac_lock_and_unlock_preserves_password_then_routes_mac_keyboard()
{
    let win_dir = temp_config_dir("combine-lock-win");
    let mac_dir = temp_config_dir("combine-lock-mac");
    let win_id = Uuid::from_u128(821);
    let mac_id = Uuid::from_u128(822);

    let (win_h, win_back) = MockPlatform::with_os(Os::Windows, vec![display(1, 800, 600)]);
    let (mac_h, mac_back) = MockPlatform::with_os(Os::MacOs, vec![display(2, 800, 600)]);
    let win = Engine::start_with_backend(
        win_dir.clone(),
        win_back,
        loopback_start_opts(win_id, "WinPC"),
    )
    .unwrap();
    let mac = Engine::start_with_backend(
        mac_dir.clone(),
        mac_back,
        loopback_start_opts(mac_id, "MacBook"),
    )
    .unwrap();

    let code = win.create_space("CombineLock", None).unwrap();
    mac.join_space_at(&code, None, &[win.listen_addr().unwrap()])
        .unwrap();
    assert!(wait_until(WAIT, || win.snapshot().active_host == win_id
        && mac.snapshot().active_host == win_id
        && mac_h.is_grabbed()));

    // Place Windows left [0, 800), Mac right [800, 1600).
    let mut layout = win.snapshot().layout;
    for p in &mut layout.placements {
        p.gx = if p.host == win_id { 0 } else { 800 };
        p.gy = 0;
    }
    win.set_layout(layout).unwrap();
    assert!(wait_until(WAIT, || win.snapshot().layout == mac.snapshot().layout));

    // 1. Lock Mac while focus is on Windows.
    mac_h.block_input(InputBlock::Lock, true);
    assert!(mac_h.wait_for_grab(false, WAIT));

    // Clicking on Windows while Mac is locked MUST NOT grab the locked Mac (password protection).
    assert!(!win_h.emit(CapturedEvent::Button {
        button: Button::Left,
        down: true,
    }));
    assert!(!win_h.emit(CapturedEvent::Button {
        button: Button::Left,
        down: false,
    }));
    std::thread::sleep(Duration::from_millis(80));
    assert!(!mac_h.is_grabbed(), "locked Mac must never be grabbed by Windows click");
    assert!(!mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_P,
        down: true,
    }));
    assert!(!mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_P,
        down: false,
    }));
    assert!(win_h.injected().is_empty(), "password typed on locked Mac must never reach Windows");

    // 2. Unlock Mac: right after unlock, Mac still keeps its own devices local (0.7 rule).
    mac_h.block_input(InputBlock::Lock, false);
    std::thread::sleep(Duration::from_millis(80));
    assert!(!mac_h.is_grabbed());
    assert!(!mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_L,
        down: true,
    }));
    assert!(!mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_L,
        down: false,
    }));

    // 3. Owner clicks a text field on Windows -> unlocked Mac grabs and forwards typing!
    win_h.clear_injected();
    assert!(!win_h.emit(CapturedEvent::Button {
        button: Button::Left,
        down: true,
    }));
    assert!(!win_h.emit(CapturedEvent::Button {
        button: Button::Left,
        down: false,
    }));
    assert!(
        mac_h.wait_for_grab(true, WAIT),
        "unlocked Mac must grab when owner clicks Windows with Combine devices on"
    );
    assert!(mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_A,
        down: true,
    }));
    assert!(mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_A,
        down: false,
    }));
    assert!(win_h.wait_for_injected(WAIT, |events| {
        events.contains(&InjectedEvent::Key {
            usage: hid::KEY_A,
            down: true,
        }) && events.contains(&InjectedEvent::Key {
            usage: hid::KEY_A,
            down: false,
        })
    }));

    win.shutdown();
    mac.shutdown();
    let _ = std::fs::remove_dir_all(win_dir);
    let _ = std::fs::remove_dir_all(mac_dir);
}

#[test]
fn combine_devices_off_click_on_windows_keeps_restarted_mac_independent() {
    let win_dir = temp_config_dir("combine-off-win");
    let mac_dir = temp_config_dir("combine-off-mac");
    let win_id = Uuid::from_u128(831);
    let mac_id = Uuid::from_u128(832);

    let start_win = || {
        let (handle, backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let engine = Engine::start_with_backend(
            win_dir.clone(),
            backend,
            loopback_start_opts(win_id, "WinPC"),
        )
        .unwrap();
        (handle, engine)
    };
    let start_mac = || {
        let (handle, backend) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);
        let engine = Engine::start_with_backend(
            mac_dir.clone(),
            backend,
            loopback_start_opts(mac_id, "MacBook"),
        )
        .unwrap();
        (handle, engine)
    };

    let (_win_h, win) = start_win();
    let (_mac_h, mac) = start_mac();
    let code = win.create_space("CombineOff", None).unwrap();
    mac.join_space_at(&code, None, &[win.listen_addr().unwrap()])
        .unwrap();
    assert!(wait_until(WAIT, || mac
        .snapshot()
        .peers
        .iter()
        .any(|p| p.id == win_id && p.online)));
    let mut opts = win.snapshot().options;
    opts.combine_devices = false;
    win.set_options(opts);
    assert!(wait_until(WAIT, || !mac.snapshot().options.combine_devices));
    win.shutdown();
    mac.shutdown();

    let (win_h, win) = start_win();
    let (mac_h, mac) = start_mac();
    mac.connect_manual(&win.listen_addr().unwrap().to_string())
        .unwrap();
    assert!(wait_until(WAIT, || win
        .snapshot()
        .peers
        .iter()
        .any(|p| p.id == mac_id && p.online)
        && mac
            .snapshot()
            .peers
            .iter()
            .any(|p| p.id == win_id && p.online)));

    assert!(!win_h.emit(CapturedEvent::Button {
        button: Button::Left,
        down: true,
    }));
    assert!(!win_h.emit(CapturedEvent::Button {
        button: Button::Left,
        down: false,
    }));
    std::thread::sleep(Duration::from_millis(80));
    assert!(!mac_h.is_grabbed());
    assert!(!mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_K,
        down: true,
    }));
    assert!(!mac_h.emit(CapturedEvent::Key {
        usage: hid::KEY_K,
        down: false,
    }));
    assert!(win_h.injected().is_empty());

    win.shutdown();
    mac.shutdown();
    let _ = std::fs::remove_dir_all(win_dir);
    let _ = std::fs::remove_dir_all(mac_dir);
}

/// Regression test for the `FocusTake` + `ReplayLocal` race (found by random stress test seed 1022):
/// When `combine_devices == false`, a grabbed computer that clicks or presses a key reclaims focus
/// and replays that press locally on `seam-inject`. If the user releases the button right after
/// focus flips to local (before `seam-inject` runs `replay_local`), the physical release reaches
/// the OS before the replayed press, leaving the button stuck down forever.
#[test]
fn focus_take_replay_does_not_leave_button_stuck_when_released_immediately() {
    let dir_a = temp_config_dir("replay-race-a");
    let dir_b = temp_config_dir("replay-race-b");
    let id_a = Uuid::from_u128(841);
    let id_b = Uuid::from_u128(842);

    let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let (mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);

    let engine_a = Engine::start_with_backend(
        dir_a.clone(),
        backend_a,
        loopback_start_opts(id_a, "WinHost"),
    )
    .unwrap();
    let engine_b = Engine::start_with_backend(
        dir_b.clone(),
        backend_b,
        loopback_start_opts(id_b, "MacHost"),
    )
    .unwrap();

    let mut opts = engine_a.snapshot().options;
    opts.combine_devices = false;
    engine_a.set_options(opts);

    let code = engine_a.create_space("ReplayRace", None).unwrap();
    engine_b
        .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
        .unwrap();

    assert!(wait_until(WAIT, || {
        !engine_b.snapshot().options.combine_devices
            && engine_b.snapshot().active_host == id_a
            && mock_b.is_grabbed()
            && !mock_a.is_grabbed()
    }));

    // Repeatedly click quickly on the grabbed host and release right as focus returns locally,
    // checking after EVERY round that `Button::Right` never ends stuck down (testing both the
    // online `FocusGrant` path and the offline `trigger_focus_take` LocalReplay path).
    for round in 0..40 {
        if !mock_b.is_grabbed() {
            mock_a.emit(CapturedEvent::Button { button: Button::Left, down: true });
            mock_a.emit(CapturedEvent::Button { button: Button::Left, down: false });
            assert!(
                mock_b.wait_for_grab(true, WAIT),
                "round {round}: B did not re-grab\n{}\n{}",
                engine_a.focus_report(),
                engine_b.focus_report()
            );
            // B hides its cursor a moment before it sends the grant. A press in that moment asks
            // a computer that does not have the cursor yet, and is lost; no hand is that fast.
            assert!(mock_a.wait_for_grab(false, WAIT));
        }
        mock_b.clear_injected();
        let sup_down = mock_b.emit(CapturedEvent::Button {
            button: Button::Right,
            down: true,
        });
        assert!(sup_down, "round {round}: press on grabbed B must be swallowed");
        assert!(
            mock_b.wait_for_grab(false, WAIT),
            "round {round}: B did not ungrab\n{}\n{}",
            engine_a.focus_report(),
            engine_b.focus_report()
        );
        let sup_up = mock_b.emit(CapturedEvent::Button {
            button: Button::Right,
            down: false,
        });
        // The system takes the release once the hook has let it through.
        let now = Instant::now();
        std::thread::sleep(Duration::from_millis(15));
        let mut stream: Vec<(Instant, bool, bool)> = Vec::new();
        if !sup_up {
            stream.push((now, true, false));
        }
        for (t, ev) in mock_b.injected_since(0) {
            if let InjectedEvent::Button { button: Button::Right, down } = ev {
                stream.push((t, false, down));
            }
        }
        stream.sort_by_key(|&(t, _, _)| t);
        let mut held = false;
        for &(_, _, down) in &stream {
            held = down;
        }
        assert!(
            !held,
            "round {round}: Button::Right was left STUCK DOWN on B after FocusTake + immediate release! stream={stream:?}"
        );
    }

    engine_a.shutdown();
    engine_b.shutdown();
    let _ = std::fs::remove_dir_all(dir_a);
    let _ = std::fs::remove_dir_all(dir_b);
}
