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
        let a_id = Uuid::from_u128(1101);
        let b_id = Uuid::from_u128(1102);
        let dir_a = temp_config_dir("handoff-a");
        let dir_b = temp_config_dir("handoff-b");
        let (mock_a, back_a) = MockPlatform::with_os(Os::MacOs, vec![display(1, 800, 600)]);
        let (mock_b, back_b) = MockPlatform::with_os(Os::Windows, vec![display(2, 800, 600)]);
        let opts = |id, name| EngineStartOptions {
            peer_timeout: Duration::from_secs(4),
            permission_poll_interval: Duration::from_millis(80),
            ..loopback_start_opts(id, name)
        };
        let a = Engine::start_with_backend(dir_a.clone(), back_a, opts(a_id, "trackpad")).unwrap();
        let b = Engine::start_with_backend(dir_b.clone(), back_b, opts(b_id, "controlled")).unwrap();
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
