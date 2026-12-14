use super::*;
use crate::mock::MockHandle;
use seam_platform::InputBlock;

const WAIT: Duration = Duration::from_secs(5);

struct Pair {
    a: Engine,
    b: Engine,
    mouse: MockHandle,
    target: MockHandle,
    a_id: Uuid,
    b_id: Uuid,
    dir_a: PathBuf,
    dir_b: PathBuf,
}

impl Pair {
    fn new(driver: Os, receiver: Os, loss: bool) -> Self {
        let a_id = Uuid::from_u128(701);
        let b_id = Uuid::from_u128(702);
        let dir_a = temp_config_dir("sleep-driver");
        let dir_b = temp_config_dir("sleep-target");
        let (mouse, back_a) = MockPlatform::with_os(driver, vec![display(1, 800, 600)]);
        let (target, back_b) = MockPlatform::with_os(receiver, vec![display(2, 800, 600)]);
        let opts = |id, name| EngineStartOptions {
            // These add several computers in a row; joining that closes by itself has its own tests.
            auto_close_joins: false,
            peer_timeout: Duration::from_secs(4),
            permission_poll_interval: Duration::from_millis(80),
            ..loopback_start_opts(id, name)
        };
        let a = Engine::start_with_backend(dir_a.clone(), back_a, opts(a_id, "driver")).unwrap();
        let mut receiver_opts = opts(b_id, "receiver");
        if loss {
            receiver_opts.udp_fault = UdpFaultConfig {
                drop_percent: 25,
                reorder_depth: 3,
                seed: 19,
                block_udp: false,
                ..Default::default()
            };
        }
        let b = Engine::start_with_backend(dir_b.clone(), back_b, receiver_opts).unwrap();
        let code = a.create_space("Sleep", None).unwrap();
        b.join_space_at(&code, None, &[a.listen_addr().unwrap()])
            .unwrap();
        assert!(wait_until(WAIT, || a
            .snapshot()
            .peers
            .iter()
            .any(|p| p.online)
            && b.snapshot().active_host == a_id));
        let mut layout = a.snapshot().layout;
        for p in &mut layout.placements {
            p.gx = if p.host == a_id { 0 } else { 800 };
            p.gy = 0;
        }
        a.set_layout(layout).unwrap();
        assert!(wait_until(WAIT, || a.snapshot().layout == b.snapshot().layout));
        Self {
            a,
            b,
            mouse,
            target,
            a_id,
            b_id,
            dir_a,
            dir_b,
        }
    }

    fn edge(&self) -> bool {
        self.mouse.emit(CapturedEvent::Move {
            x: 799.0,
            y: 300.0,
            dx: 10.0,
            dy: 0.0,
        })
    }

    fn cross(&self) {
        assert!(self.edge());
        self.assert_crossed();
    }

    /// A reconnected peer shows as online about a millisecond before its edge opens.
    fn cross_after_reconnect(&self) {
        assert!(wait_until(WAIT, || self.edge()));
        self.assert_crossed();
    }

    fn assert_crossed(&self) {
        assert!(wait_until(WAIT, || self.a.snapshot().active_host
            == self.b_id
            && self.b.snapshot().active_host == self.b_id
            && self.mouse.is_grabbed()
            && !self.target.is_grabbed()));
    }

    fn held(&self, down: bool) {
        self.mouse.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_SHIFT,
            down,
        });
        self.mouse.emit(CapturedEvent::Button {
            button: Button::Left,
            down,
        });
    }

    fn received(&self, down: bool) -> bool {
        self.target.wait_for_injected(WAIT, |events| {
            events.contains(&InjectedEvent::Key {
                usage: hid::KEY_LEFT_SHIFT,
                down,
            }) && events.contains(&InjectedEvent::Button {
                button: Button::Left,
                down,
            })
        })
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        self.a.shutdown();
        self.b.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir_a);
        let _ = std::fs::remove_dir_all(&self.dir_b);
    }
}

#[test]
fn unlock_without_a_lock_report_releases_only_this_hosts_devices() {
    let p = Pair::new(Os::MacOs, Os::Windows, false);
    p.cross();
    p.mouse.block_input(InputBlock::Lock, false);
    assert!(p.mouse.wait_for_grab(false, WAIT));
    assert!(!p.mouse.emit(CapturedEvent::Key { usage: hid::KEY_A, down: true }));
    assert!(!p.mouse.emit(CapturedEvent::Key { usage: hid::KEY_A, down: false }));
    assert_eq!(p.b.snapshot().active_host, p.b_id);
    assert!(!p.target.is_grabbed());
    p.cross();
}

#[test]
fn refused_entry_returns_to_driver_and_next_grant_enters_at_the_edge() {
    let p = Pair::new(Os::MacOs, Os::Windows, false);
    p.target.reject_next_entry();
    assert!(p.edge());
    assert!(p.mouse.wait_for_injected(WAIT, |events| events.contains(
        &InjectedEvent::MoveAbs { display_id: 1, x: 799.0, y: 300.0 }
    )));
    assert!(!p.mouse.is_grabbed());
    assert!(wait_until(WAIT, || p.a.snapshot().peers[0].input_status
        == seam_proto::InputAvailability::Available));
    p.cross();
    assert!(p.target.wait_for_injected(WAIT, |events| events.contains(
        &InjectedEvent::MoveAbs { display_id: 2, x: 0.0, y: 300.0 }
    )));
}

#[test]
fn sleeping_mac_receiver_releases_inputs_blocks_crossing_and_preserves_layout() {
    let p = Pair::new(Os::Windows, Os::MacOs, false);
    p.cross();
    p.held(true);
    assert!(p.received(true));
    let layout = p.a.snapshot().layout;
    let config = || crate::Config::load_or_create(&p.dir_a, None, None).unwrap();
    assert!(wait_until(WAIT, || config()
        .layout_profiles
        .is_some_and(|p| !p.is_empty())));
    let profiles = config().layout_profiles;
    p.target.block_input(InputBlock::Display, true);
    p.target.block_input(InputBlock::System, true);
    assert!(wait_until(WAIT, || p.a.snapshot().active_host == p.a_id
        && p.a.snapshot().peers.iter().any(
            |h| h.online && h.input_status == seam_proto::InputAvailability::Asleep
        )
        && !p.mouse.is_grabbed()));
    assert!(p.received(false));
    p.held(false);
    p.target.block_input(InputBlock::System, false);
    assert!(!p.edge());
    p.target.set_displays(Vec::new());
    p.target.set_displays(vec![display(2, 800, 600)]);
    assert_eq!(p.a.snapshot().layout, layout);
    p.target.block_input(InputBlock::Display, false);
    assert!(wait_until(WAIT, || p.a.snapshot().peers[0].input_status
        == seam_proto::InputAvailability::Available));
    assert!(!p.target.is_grabbed());
    assert_eq!(p.a.snapshot().layout, layout);
    assert_eq!(config().layout_profiles, profiles);
    p.cross();
}

#[test]
fn sleeping_mac_driver_and_windows_receiver_both_get_their_own_cursor() {
    let p = Pair::new(Os::MacOs, Os::Windows, false);
    p.cross();
    p.held(true);
    assert!(p.received(true));
    p.mouse.block_input(InputBlock::System, true);
    assert!(wait_until(WAIT, || !p.mouse.is_grabbed()
        && !p.target.is_grabbed()
        && p.b.snapshot().peers[0].input_status
            == seam_proto::InputAvailability::Asleep
        && p.b.snapshot().active_host == p.b_id));
    assert!(p.received(false));
    p.mouse.block_input(InputBlock::System, false);
    assert!(wait_until(WAIT, || p.b.snapshot().peers[0].input_status
        == seam_proto::InputAvailability::Available));
    assert!(!p.mouse.emit(CapturedEvent::Move {
        x: 400.0,
        y: 300.0,
        dx: 2.0,
        dy: 0.0
    }));
    assert!(!p.target.is_grabbed());
    assert!(!p.mouse.is_grabbed());
    p.cross();
}

#[test]
fn locking_a_mac_brings_its_devices_home_but_peers_can_still_drive_it() {
    let p = Pair::new(Os::MacOs, Os::Windows, false);
    p.cross();
    p.mouse.block_input(InputBlock::Lock, true);
    p.mouse.block_input(InputBlock::Lock, true);
    assert!(p.mouse.wait_for_grab(false, WAIT));
    // Typing the password stays on the Mac.
    assert!(!p.mouse.emit(CapturedEvent::Key { usage: hid::KEY_A, down: true }));
    assert!(!p.mouse.emit(CapturedEvent::Key { usage: hid::KEY_A, down: false }));
    assert_eq!(p.b.snapshot().active_host, p.b_id);
    p.target.emit(CapturedEvent::Move { x: 200.0, y: 300.0, dx: 200.0, dy: 0.0 });
    assert!(p.target.emit(CapturedEvent::Move { x: 0.0, y: 300.0, dx: -200.0, dy: 0.0 }));
    assert!(wait_until(WAIT, || p.a.snapshot().active_host == p.a_id && p.target.is_grabbed()));
    p.mouse.block_input(InputBlock::Lock, false);
    assert!(!p.mouse.emit(CapturedEvent::Key { usage: hid::KEY_A, down: true }));
    assert!(!p.mouse.emit(CapturedEvent::Key { usage: hid::KEY_A, down: false }));
    assert!(p.target.is_grabbed() && !p.mouse.is_grabbed());
    assert_eq!(
        p.b.snapshot().peers[0].input_status,
        seam_proto::InputAvailability::Available
    );
}

#[test]
fn lock_reconnect_before_unlock_and_two_sleeping_hosts_keep_devices_local() {
    let p = Pair::new(Os::Windows, Os::MacOs, false);
    p.cross();
    p.mouse.block_input(InputBlock::Lock, true);
    assert!(wait_until(WAIT, || !p.mouse.is_grabbed()
        && p.b.snapshot().peers[0].input_status
            == seam_proto::InputAvailability::Unavailable));
    p.b.drop_test_link(p.a_id);
    assert!(wait_until(WAIT, || !p.a.snapshot().peers[0].online
        && !p.b.snapshot().peers[0].online));
    p.b.connect_manual(&p.a.listen_addr().unwrap().to_string())
        .unwrap();
    assert!(wait_until(WAIT, || p.b.snapshot().peers[0].online
        && p.b.snapshot().peers[0].input_status
            == seam_proto::InputAvailability::Unavailable));
    p.mouse.block_input(InputBlock::Lock, false);
    p.mouse.block_input(InputBlock::Lock, false);
    assert!(wait_until(WAIT, || p.b.snapshot().peers[0].input_status
        == seam_proto::InputAvailability::Available));
    for device in [&p.mouse, &p.target] {
        assert!(!device.is_grabbed());
        assert!(!device.emit(CapturedEvent::Key {
            usage: hid::KEY_A,
            down: true
        }));
        assert!(!device.emit(CapturedEvent::Key {
            usage: hid::KEY_A,
            down: false
        }));
    }
    p.mouse.block_input(InputBlock::Display, true);
    p.mouse.block_input(InputBlock::Lock, true);
    p.target.block_input(InputBlock::System, true);
    assert!(wait_until(WAIT, || p.a.snapshot().peers[0].input_status
        == seam_proto::InputAvailability::Asleep
        && p.b.snapshot().peers[0].input_status
            == seam_proto::InputAvailability::Asleep));
    p.mouse.block_input(InputBlock::Display, false);
    p.target.block_input(InputBlock::System, false);
    assert!(wait_until(WAIT, || p.b.snapshot().peers[0].input_status
        == seam_proto::InputAvailability::Unavailable));
    p.mouse.block_input(InputBlock::Lock, false);
    assert!(wait_until(WAIT, || p.b.snapshot().peers[0].input_status
        == seam_proto::InputAvailability::Available));
    assert!(!p.mouse.is_grabbed() && !p.target.is_grabbed());
    p.cross();
}

#[test]
fn input_worker_lease_survives_short_stalls_and_releases_a_ping_responsive_hang() {
    let p = Pair::new(Os::Windows, Os::MacOs, true);
    p.cross();
    for _ in 0..3 {
        p.target.clear_injected();
        p.target.delay_motion(Duration::from_millis(100));
        p.mouse.emit(CapturedEvent::Move {
            x: 400.0,
            y: 300.0,
            dx: 2.0,
            dy: 0.0,
        });
        p.mouse.emit(CapturedEvent::Wheel {
            dx: 0.0,
            dy: 120.0,
            precise: false,
        });
        assert!(p.target.wait_for_injected(WAIT, |es| es
            .iter()
            .any(|e| matches!(e, InjectedEvent::MoveRel { .. }))));
        assert!(p.mouse.is_grabbed());
    }
    assert!(wait_until(WAIT, || p.mouse.activity_refreshes() > 0
        && p.target.activity_refreshes() > 0));
    std::thread::sleep(Duration::from_secs(2));
    let idle = (p.mouse.activity_refreshes(), p.target.activity_refreshes());
    // Keep the pointer still for longer than the input-worker lease.
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!(
        idle,
        (p.mouse.activity_refreshes(), p.target.activity_refreshes())
    );
    assert!(p.mouse.is_grabbed());
    p.target.delay_motion(Duration::from_secs(10));
    p.mouse.emit(CapturedEvent::Move {
        x: 400.0,
        y: 300.0,
        dx: 2.0,
        dy: 0.0,
    });
    p.mouse.emit(CapturedEvent::Wheel {
        dx: 0.0,
        dy: 120.0,
        precise: false,
    });
    assert!(wait_until(Duration::from_secs(9), || !p.mouse.is_grabbed()
        && p.a.snapshot().peers[0].input_status
            == seam_proto::InputAvailability::Unavailable
        && p.a.snapshot().peers[0].online));
    assert!(!p.edge());
    assert!(wait_until(WAIT, || p.a.snapshot().peers[0].input_status
        == seam_proto::InputAvailability::Available));
    p.cross();
}

#[test]
fn revoked_injection_permission_releases_held_inputs_when_access_returns() {
    let p = Pair::new(Os::Windows, Os::MacOs, false);
    p.cross();
    p.held(true);
    assert!(p.received(true));
    p.target.set_permissions(false, true);
    assert!(wait_until(WAIT, || !p.mouse.is_grabbed()
        && p.a.snapshot().active_host == p.a_id
        && p.a.snapshot().peers[0].input_status
            == seam_proto::InputAvailability::Unavailable));
    assert!(!p.edge());
    p.held(false);
    p.target.set_permissions(true, true);
    assert!(p.received(false));
    assert!(wait_until(WAIT, || p.a.snapshot().peers[0].input_status
        == seam_proto::InputAvailability::Available));
    p.cross();
}

#[test]
fn sleeping_disconnect_preserves_profile_and_reconnect_reopens_edge() {
    let p = Pair::new(Os::Windows, Os::MacOs, false);
    p.cross();
    let layout = p.a.snapshot().layout;
    let config = || crate::Config::load_or_create(&p.dir_a, None, None).unwrap();
    assert!(wait_until(WAIT, || config()
        .layout_profiles
        .is_some_and(|p| !p.is_empty())));
    let saved = config().layout_profiles;
    p.target.block_input(InputBlock::System, true);
    assert!(wait_until(WAIT, || !p.mouse.is_grabbed()
        && p.a.snapshot().peers[0].input_status
            == seam_proto::InputAvailability::Asleep));
    p.b.drop_test_link(p.a_id);
    assert!(wait_until(WAIT, || !p.a.snapshot().peers[0].online
        && !p.b.snapshot().peers[0].online));
    assert_eq!(
        p.a.snapshot().peers[0].input_status,
        seam_proto::InputAvailability::Asleep
    );
    assert_eq!(p.a.snapshot().layout, layout);
    assert_eq!(config().layout_profiles, saved);
    assert!(!p.edge());

    assert_eq!(p.b.snapshot().layout, layout);
    p.target.block_input(InputBlock::System, false);
    p.b.connect_manual(&p.a.listen_addr().unwrap().to_string())
        .unwrap();
    assert!(wait_until(WAIT, || {
        let peer = &p.a.snapshot().peers[0];
        peer.online && peer.input_status == seam_proto::InputAvailability::Available
    }));
    assert_eq!(p.a.snapshot().layout, layout);
    assert_eq!(config().layout_profiles, saved);
    p.cross_after_reconnect();
}
