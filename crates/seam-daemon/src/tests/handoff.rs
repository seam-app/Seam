//! The cursor is driven from one computer while it sits on another (a Mac trackpad moving the
//! pointer on the Windows screen) and crosses back. The computer under the cursor decides the
//! crossing, so the driver keeps sending motion for the old focus epoch until the grant reaches
//! it. That travel must arrive on the new focus host instead of being thrown away, and a prompt
//! on the secure desktop of the controlled computer must hand everything back.

use super::*;
use crate::mock::MockHandle;
use seam_platform::InputBlock;

const WAIT: Duration = Duration::from_secs(5);

struct Pair {
    a: Engine,
    b: Engine,
    mock_a: MockHandle,
    mock_b: MockHandle,
    a_id: Uuid,
    b_id: Uuid,
    dir_a: PathBuf,
    dir_b: PathBuf,
}

impl Pair {
    /// A (a Mac with the trackpad) is left of B (Windows). A creates the Space and holds the cursor.
    fn new() -> Self {
        Self::with_echo_on_b(true)
    }

    /// `b_echoes: false` makes B hand the cursor over as 0.8.5 did: it never sends an echo.
    fn with_echo_on_b(b_echoes: bool) -> Self {
        let a_id = Uuid::from_u128(1101);
        let b_id = Uuid::from_u128(1102);
        let dir_a = temp_config_dir("handoff-a");
        let dir_b = temp_config_dir("handoff-b");
        let (mock_a, back_a) = MockPlatform::with_os(Os::MacOs, vec![display(1, 800, 600)]);
        let (mock_b, back_b) = MockPlatform::with_os(Os::Windows, vec![display(2, 800, 600)]);
        let opts = |id, name| EngineStartOptions {
            // These add several computers in a row; joining that closes by itself has its own tests.
            auto_close_joins: false,
            peer_timeout: Duration::from_secs(4),
            permission_poll_interval: Duration::from_millis(80),
            ..loopback_start_opts(id, name)
        };
        let a = Engine::start_with_backend(dir_a.clone(), back_a, opts(a_id, "trackpad")).unwrap();
        let opts_b = EngineStartOptions { handoff_echo: b_echoes, ..opts(b_id, "controlled") };
        let b = Engine::start_with_backend(dir_b.clone(), back_b, opts_b).unwrap();
        let code = a.create_space("Handoff", None).unwrap();
        b.join_space_at(&code, None, &[a.listen_addr().unwrap()])
            .unwrap();
        assert!(wait_until(WAIT, || a.snapshot().peers.iter().any(|p| p.online)
            && b.snapshot().active_host == a_id
            && mock_b.is_grabbed()));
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
            mock_a,
            mock_b,
            a_id,
            b_id,
            dir_a,
            dir_b,
        }
    }

    /// A's trackpad carries the cursor over the shared edge onto B.
    fn cross_to_b(&self) {
        assert!(wait_until(WAIT, || self.mock_a.emit(CapturedEvent::Move {
            x: 799.0,
            y: 300.0,
            dx: 10.0,
            dy: 0.0,
        })));
        assert!(wait_until(WAIT, || self.a.snapshot().active_host == self.b_id
            && self.b.snapshot().active_host == self.b_id
            && self.mock_a.is_grabbed()
            && !self.mock_b.is_grabbed()));
    }

    /// The hand moves A's trackpad by `(dx, dy)`, reported the way the operating system does it.
    /// While A holds its own cursor the event carries the new position, stopped at the screen
    /// border, and the cursor moves unless A swallows the event. While A is grabbed only the
    /// delta counts.
    fn hand(&self, dx: f64, dy: f64) {
        if self.mock_a.is_grabbed() && self.trackpad(dx, dy) {
            return;
        }
        let (_, x, y) = self.mock_a.cursor_pos();
        let (nx, ny) = ((x + dx).clamp(0.0, 799.0), (y + dy).clamp(0.0, 599.0));
        if !self.mock_a.emit(CapturedEvent::Move { x: nx, y: ny, dx, dy }) {
            self.mock_a.nudge_cursor(nx - x, ny - y);
        }
    }

    fn set_combine_devices(&self, on: bool) {
        let mut opts = self.a.snapshot().options;
        opts.combine_devices = on;
        self.a.set_options(opts);
        assert!(wait_until(WAIT, || self.b.snapshot().options.combine_devices == on));
    }

    /// The hand goes 520 units right from A's x = 700 and then 650 units left, a unit down per
    /// event on the way out and a unit up on the way back. Both edges are crossed in the middle of
    /// an event, and B is slow once on the way back, so A keeps sending while the cursor is
    /// already being handed over. The cursor must end exactly where the hand's travel puts it.
    fn round_trip_keeps_all_travel(&self) {
        self.mock_a.set_cursor_pos(1, 700.0, 300.0);
        for _ in 0..40 {
            self.hand(13.0, 1.0);
            std::thread::sleep(Duration::from_millis(2));
        }
        // 99 units to A's border, then 421 on B, counted from its border.
        assert!(
            wait_until(WAIT, || self.mock_b.cursor_pos() == (2, 421.0, 340.0)),
            "cursor on B after the way out: {:?}",
            self.mock_b.cursor_pos()
        );
        assert_eq!(self.b.snapshot().active_host, self.b_id);

        for i in 0..50 {
            if i == 30 {
                self.mock_b.delay_motion(Duration::from_millis(60));
            }
            self.hand(-13.0, -1.0);
            std::thread::sleep(Duration::from_millis(2));
        }
        // 421 units to B's border, then 229 on A, counted from its border.
        assert!(
            wait_until(WAIT, || self.mock_a.cursor_pos() == (1, 570.0, 290.0)),
            "cursor on A after the way back: {:?}",
            self.mock_a.cursor_pos()
        );
        assert_eq!(self.a.snapshot().active_host, self.a_id);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(self.mock_a.cursor_pos(), (1, 570.0, 290.0));
    }

    /// A's grabbed trackpad moves by `(dx, dy)`. Returns whether A swallowed the event.
    fn trackpad(&self, dx: f64, dy: f64) -> bool {
        self.mock_a.emit(CapturedEvent::Move {
            x: 400.0,
            y: 300.0,
            dx,
            dy,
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

/// Sum of the relative moves injected after the last absolute placement.
fn travel_after_entry(events: &[InjectedEvent]) -> Option<(f64, f64)> {
    let entry = events
        .iter()
        .rposition(|e| matches!(e, InjectedEvent::MoveAbs { .. }))?;
    Some(events[entry + 1..].iter().fold((0.0, 0.0), |acc, e| match e {
        InjectedEvent::MoveRel { dx, dy } => (acc.0 + dx, acc.1 + dy),
        _ => acc,
    }))
}

#[test]
fn travel_made_while_the_cursor_is_handed_back_reaches_the_driver() {
    let p = Pair::new();
    p.cross_to_b();
    p.mock_a.clear_injected();

    // The cursor rests 5 units from B's shared edge. B is slow to apply the next move, which
    // stands in for a slow network: A does not hear about the crossing for a while.
    assert!(p.trackpad(5.0, 0.0));
    assert!(wait_until(WAIT, || p.mock_b.cursor_pos() == (2, 5.0, 300.0)));
    p.mock_b.delay_motion(Duration::from_millis(250));
    assert!(p.trackpad(-50.0, 0.0));
    std::thread::sleep(Duration::from_millis(80));

    // The hand keeps moving. A still believes the cursor is on B and forwards this travel.
    for _ in 0..5 {
        assert!(p.trackpad(-10.0, 2.0));
        std::thread::sleep(Duration::from_millis(5));
    }

    // B hands the cursor back at the shared edge...
    assert!(wait_until(WAIT, || p.a.snapshot().active_host == p.a_id
        && p.b.snapshot().active_host == p.a_id
        && !p.mock_a.is_grabbed()
        && p.mock_b.is_grabbed()));
    assert!(p.mock_a.wait_for_injected(WAIT, |events| events.contains(
        &InjectedEvent::MoveAbs { display_id: 1, x: 799.0, y: 300.0 }
    )));

    // ...and nothing of the hand's travel is lost: the 45 units of the crossing move that went
    // past B's edge, then the 50 sent while A did not know yet.
    assert!(
        p.mock_a.wait_for_injected(WAIT, |events| travel_after_entry(events)
            == Some((-95.0, 10.0))),
        "travel after the entry: {:?}",
        travel_after_entry(&p.mock_a.injected())
    );
    assert_eq!(p.mock_a.cursor_pos(), (1, 704.0, 310.0));

    // Nothing is applied twice, and the next crossing starts clean.
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(travel_after_entry(&p.mock_a.injected()), Some((-95.0, 10.0)));
    p.mock_b.clear_injected();
    p.cross_to_b();
    assert!(p.trackpad(7.0, 3.0));
    assert!(p.mock_b.wait_for_injected(WAIT, |events| events
        .contains(&InjectedEvent::MoveRel { dx: 7.0, dy: 3.0 })));
}

#[test]
fn the_part_of_a_crossing_move_beyond_the_drivers_own_edge_arrives_on_the_other_computer() {
    let p = Pair::new();
    p.mock_a.set_cursor_pos(1, 780.0, 300.0);
    p.hand(10.0, 0.0);
    p.mock_b.clear_injected();

    // The cursor is 9 units from A's border and the hand moves 30: 21 belong to B.
    p.hand(30.0, 4.0);
    assert!(wait_until(WAIT, || p.b.snapshot().active_host == p.b_id && p.mock_a.is_grabbed()));
    assert!(
        p.mock_b.wait_for_injected(WAIT, |events| travel_after_entry(events) == Some((21.0, 0.0))),
        "travel on B after the entry: {:?}",
        p.mock_b.injected()
    );
    assert_eq!(p.mock_b.cursor_pos(), (2, 21.0, 304.0));
}

#[test]
fn a_round_trip_over_the_edge_loses_none_of_the_hands_travel() {
    Pair::new().round_trip_keeps_all_travel();
}

#[test]
fn a_round_trip_loses_no_travel_with_combine_devices_off() {
    let p = Pair::new();
    p.set_combine_devices(false);
    p.round_trip_keeps_all_travel();
}

#[test]
fn motion_that_outran_its_grant_is_applied_when_the_grant_lands() {
    let p = Pair::new();
    p.mock_b.clear_injected();

    // UDP motion for the next focus epoch reaches B before the grant that travels over TCP.
    let next_epoch = p.a.test_focus_epoch() + 1;
    p.b.test_inject_udp_motion(
        p.a_id,
        seam_proto::Motion { epoch: next_epoch, seq: 1, cum_dx: 7.0, cum_dy: 2.0 },
    );
    std::thread::sleep(Duration::from_millis(50));
    assert!(p.mock_b.injected().is_empty());

    // The hand stops right after the crossing: no later packet repairs the early one.
    p.cross_to_b();
    assert_eq!(p.b.test_focus_epoch(), next_epoch);
    assert!(
        p.mock_b.wait_for_injected(WAIT, |events| travel_after_entry(events) == Some((7.0, 2.0))),
        "travel on B after the entry: {:?}",
        p.mock_b.injected()
    );
}

#[test]
fn a_secure_desktop_prompt_on_the_controlled_computer_hands_everything_back() {
    let p = Pair::new();
    p.cross_to_b();

    // A holds Shift and the left button on B.
    assert!(p.mock_a.emit(CapturedEvent::Key { usage: hid::KEY_LEFT_SHIFT, down: true }));
    assert!(p.mock_a.emit(CapturedEvent::Button { button: Button::Left, down: true }));
    assert!(p.mock_b.wait_for_injected(WAIT, |events| events
        .contains(&InjectedEvent::Key { usage: hid::KEY_LEFT_SHIFT, down: true })
        && events.contains(&InjectedEvent::Button { button: Button::Left, down: true })));

    // A UAC prompt switches B to the secure desktop, where injected input is refused.
    p.mock_b.block_input(InputBlock::Desktop, true);

    // A gets its cursor back without doing anything, and nothing stays held on B.
    assert!(wait_until(WAIT, || p.a.snapshot().active_host == p.a_id && !p.mock_a.is_grabbed()));
    assert!(p.mock_b.wait_for_injected(WAIT, |events| events
        .contains(&InjectedEvent::Key { usage: hid::KEY_LEFT_SHIFT, down: false })
        && events.contains(&InjectedEvent::Button { button: Button::Left, down: false })));
    assert!(wait_until(WAIT, || p.a.snapshot().peers.iter().any(|h| h.online
        && h.input_status == seam_proto::InputAvailability::Unavailable)));

    // A's own input is local again, the edge towards B is closed, and the emergency hotkey is
    // harmless. B's own devices were never grabbed.
    // (The physical releases of what was held on B are swallowed: B already got its own.)
    p.mock_a.emit(CapturedEvent::Key { usage: hid::KEY_LEFT_SHIFT, down: false });
    p.mock_a.emit(CapturedEvent::Button { button: Button::Left, down: false });
    assert!(!p.mock_a.emit(CapturedEvent::Key { usage: hid::KEY_A, down: true }));
    assert!(!p.mock_a.emit(CapturedEvent::Key { usage: hid::KEY_A, down: false }));
    assert!(!p.mock_a.emit(CapturedEvent::Button { button: Button::Left, down: true }));
    assert!(!p.mock_a.emit(CapturedEvent::Button { button: Button::Left, down: false }));
    assert!(!p.trackpad(4.0, 0.0));
    assert!(!p.mock_a.emit(CapturedEvent::Move { x: 799.0, y: 300.0, dx: 10.0, dy: 0.0 }));
    assert!(!p.mock_a.emit(CapturedEvent::EmergencyRelease));
    assert!(!p.mock_a.is_grabbed());
    assert!(!p.mock_b.is_grabbed());

    // The prompt is answered: B can be reached again.
    p.mock_b.block_input(InputBlock::Desktop, false);
    assert!(wait_until(WAIT, || p.a.snapshot().peers.iter().any(|h| h.online
        && h.input_status == seam_proto::InputAvailability::Available)));
    // The emergency release keeps A's devices at home until a deliberate push at the edge.
    assert!(wait_until(WAIT, || {
        p.mock_a.emit(CapturedEvent::Move { x: 799.0, y: 300.0, dx: 10.0, dy: 0.0 });
        p.a.snapshot().active_host == p.b_id
    }));
}

/// B held the cursor that A drives and has given it back without an echo of its own (it hands
/// over as 0.8.5 did), so A is still owed one. Returns the pair, an echo that B could forge
/// (the amount in it is B's word) and where A's cursor rests.
fn driver_that_is_owed_an_echo() -> (Pair, seam_proto::Motion, (u32, f64, f64), Instant) {
    let p = Pair::with_echo_on_b(false);
    p.cross_to_b();
    let epoch_on_b = p.a.test_focus_epoch();
    for _ in 0..10 {
        p.hand(8.0, 0.0);
    }
    assert!(wait_until(WAIT, || p.mock_b.cursor_pos().1 >= 80.0));
    for _ in 0..40 {
        p.hand(-8.0, 0.0);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(wait_until(WAIT, || p.a.snapshot().active_host == p.a_id && !p.mock_a.is_grabbed()));
    let home_at = Instant::now();
    // What B carries back the old way has arrived.
    std::thread::sleep(Duration::from_millis(200));
    let settled = p.mock_a.cursor_pos();
    let forged = seam_proto::Motion { epoch: epoch_on_b, seq: 1, cum_dx: 300.0, cum_dy: -200.0 };
    (p, forged, settled, home_at)
}

/// Security review of the hand-off echo. The echo lets the computer that gave the cursor back
/// say once how much of the driver's motion it applied; the driver applies the rest to its
/// own cursor. While the driver's computer refuses remote input (here: a prompt on the secure
/// desktop) the echo must move nothing, as the travel it replaces would not have. This held
/// before the review too (the block ends the hand-off the echo belongs to); the test keeps it so.
#[test]
fn an_echo_moves_nothing_while_this_computer_refuses_remote_input() {
    let (p, forged, settled, _) = driver_that_is_owed_an_echo();
    p.mock_a.block_input(InputBlock::Desktop, true);
    std::thread::sleep(Duration::from_millis(150));
    p.a.test_inject_udp_motion(p.b_id, forged);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(p.mock_a.cursor_pos(), settled, "an echo moved the cursor while input was refused");
}

/// SEAM-09-06. The same echo long after the hand-off: the computer that once held the cursor
/// must not keep a way to move the driver's cursor by an amount of its choosing.
#[test]
fn an_echo_long_after_the_hand_off_moves_nothing() {
    let (p, forged, settled, home_at) = driver_that_is_owed_an_echo();
    std::thread::sleep((home_at + Duration::from_millis(2_300)).saturating_duration_since(Instant::now()));
    p.a.test_inject_udp_motion(p.b_id, forged);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(p.mock_a.cursor_pos(), settled, "a late echo moved the cursor");
}
