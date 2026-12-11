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

