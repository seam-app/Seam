//! Pointer speed, scroll speed and scroll direction through two engines on loopback, with the
//! mock backends. Simulated: what the mock records is what Seam asks the operating system to
//! do. Crossings at different speeds have their own bench, `feel_bench.rs`.

use seam_core::feel::{Feel, Speed};

use super::*;
use crate::mock::MockHandle;

const WAIT: Duration = Duration::from_secs(5);

/// A computer that has the cursor and one whose mouse and keyboard work on it.
struct Pair {
    controlled: Engine,
    sink: MockHandle,
    mouse: Engine,
    source: MockHandle,
    dirs: [PathBuf; 2],
}

impl Drop for Pair {
    fn drop(&mut self) {
        self.mouse.shutdown();
        self.controlled.shutdown();
        for dir in &self.dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn set_feel(engine: &Engine, feel: Feel) {
    let mut options = engine.snapshot().options;
    options.feel = feel;
    engine.set_options(options);
}

fn speed(percent: f64) -> Speed {
    Speed::new(percent)
}

fn pair(label: &str, controlled_os: Os, mouse_os: Os, feel: Feel) -> Pair {
    let dirs = [temp_config_dir(&format!("{label}-c")), temp_config_dir(&format!("{label}-m"))];
    let (controlled_id, mouse_id) = (Uuid::new_v4(), Uuid::new_v4());
    let (sink, backend) = MockPlatform::with_os(controlled_os, vec![display(1, 4000, 3000)]);
    let controlled =
        Engine::start_with_backend(dirs[0].clone(), backend, loopback_start_opts(controlled_id, "Controlled"))
            .unwrap();
    let (source, backend) = MockPlatform::with_os(mouse_os, vec![display(2, 4000, 3000)]);
    let mouse =
        Engine::start_with_backend(dirs[1].clone(), backend, loopback_start_opts(mouse_id, "Mouse")).unwrap();
    let code = controlled.create_space("Feel", None).unwrap();
    mouse.join_space_at(&code, None, &[controlled.listen_addr().unwrap()]).unwrap();
    assert!(wait_until(WAIT, || {
        let (c, m) = (controlled.snapshot(), mouse.snapshot());
        c.peers.iter().any(|p| p.id == mouse_id && p.online)
            && m.peers.iter().any(|p| p.id == controlled_id && p.online)
            && c.active_host == controlled_id
            && m.active_host == controlled_id
            && source.is_grabbed()
    }));
    if !feel.is_default() {
        set_feel(&controlled, feel);
    }
    sink.set_cursor_pos(1, 2000.0, 1500.0);
    sink.clear_injected();
    Pair { controlled, sink, mouse, source, dirs }
}

impl Pair {
    /// The other computer's hand moves by `(dx, dy)`.
    fn hand(&self, dx: f64, dy: f64) {
        assert!(self.source.emit(CapturedEvent::Move { x: 10.0, y: 10.0, dx, dy }));
    }

    fn wheel(&self, ev: ScrollEvent) {
        assert!(self.source.emit(CapturedEvent::Scroll(ev)));
    }

    #[track_caller]
    fn expect_cursor(&self, x: f64, y: f64) {
        let near = || {
            let (_, cx, cy) = self.sink.cursor_pos();
            (cx - x).abs() < 1e-6 && (cy - y).abs() < 1e-6
        };
        let arrived = wait_until(WAIT, near);
        std::thread::sleep(Duration::from_millis(40));
        assert!(arrived && near(), "cursor at {:?}, expected ({x}, {y})", self.sink.cursor_pos());
    }

    /// Wait for `count` scroll events on the controlled computer, then forget them.
    #[track_caller]
    fn scrolled(&self, count: usize) -> Vec<ScrollEvent> {
        let arrived = self.sink.wait_for_injected(WAIT, |events| scrolls(events).len() >= count);
        std::thread::sleep(Duration::from_millis(40));
        let got = scrolls(&self.sink.injected());
        assert!(arrived && got.len() == count, "{count} scroll events expected, got {got:?}");
        self.sink.clear_injected();
        got
    }
}

fn scrolls(events: &[InjectedEvent]) -> Vec<ScrollEvent> {
    events
        .iter()
        .filter_map(|e| match e {
            InjectedEvent::Scroll(ev) => Some(*ev),
            _ => None,
        })
        .collect()
}

fn notch(dx: f32, dy: f32) -> ScrollEvent {
    ScrollEvent { dx, dy, device: PointerDevice::Mouse, ..ScrollEvent::default() }
}

fn pad(dx: f32, dy: f32, phase: ScrollPhase, momentum: MomentumPhase) -> ScrollEvent {
    ScrollEvent { dx, dy, precise: true, device: PointerDevice::Trackpad, phase, momentum }
}

/// A wheel turned by notches and by fractions of one, both axes, and a touchpad gesture with
/// its momentum.
fn every_kind_of_scroll() -> Vec<ScrollEvent> {
    use MomentumPhase as M;
    use ScrollPhase as P;
    vec![
        notch(0.0, 120.0),
        notch(0.0, -120.0),
        notch(0.0, 15.0),
        notch(-120.0, 0.0),
        ScrollEvent { precise: true, ..notch(0.0, 7.25) },
        pad(0.0, 0.0, P::MayBegin, M::None),
        pad(0.5, -1.25, P::Began, M::None),
        pad(1.5, -12.0, P::Changed, M::None),
        pad(0.0, 0.0, P::Ended, M::None),
        pad(0.0, -9.0, P::None, M::Began),
        pad(0.0, -0.1, P::None, M::Changed),
        pad(0.0, 0.0, P::None, M::Ended),
    ]
}

#[test]
fn the_default_injects_exactly_what_arrives_and_tells_the_system_nothing() {
    let p = pair("feel-default", Os::Windows, Os::MacOs, Feel::default());
    let script = every_kind_of_scroll();
    for ev in &script {
        p.wheel(*ev);
    }
    assert_eq!(p.scrolled(script.len()), script);

    // Fractions whose products would round: each report arrives as it was made.
    for (dx, dy) in [(0.1, -0.3), (1.0 / 3.0, 7.7), (-1234.567, 0.0)] {
        p.sink.clear_injected();
        let sent = p.source.injected().len();
        p.hand(dx, dy);
        assert!(p.sink.wait_for_injected(WAIT, |e| e.iter().any(|e| matches!(e, InjectedEvent::MoveRel { .. }))));
        let (mut x, mut y) = (0.0, 0.0);
        for e in p.sink.injected() {
            if let InjectedEvent::MoveRel { dx, dy } = e {
                x += dx;
                y += dy;
            }
        }
        // The wire carries sums, so the last bits of a difference may already differ there.
        assert!((x - dx).abs() < 1e-9 && (y - dy).abs() < 1e-9, "({x}, {y}) for ({dx}, {dy})");
        assert_eq!(p.source.injected().len(), sent);
    }
    assert!(p.sink.keep_remainders_calls().is_empty(), "the system layer works as it always did");
    assert!(p.source.keep_remainders_calls().is_empty());
}

#[test]
fn the_pointer_moves_by_the_set_speed_and_a_slow_hand_loses_nothing() {
    let p = pair("feel-speed", Os::MacOs, Os::Windows, Feel { pointer_speed: speed(35.0), ..Feel::default() });
    assert_eq!(p.sink.keep_remainders_calls(), [true]);
    // One unit at a time: 0.35 of a point each.
    for _ in 0..200 {
        p.hand(1.0, -1.0);
    }
    p.expect_cursor(2000.0 + 70.0, 1500.0 - 70.0);
    for _ in 0..200 {
        p.hand(-1.0, 1.0);
    }
    p.expect_cursor(2000.0, 1500.0);

    set_feel(&p.controlled, Feel { pointer_speed: speed(250.0), ..Feel::default() });
    p.hand(101.0, 40.0);
    p.expect_cursor(2252.5, 1600.0);
    // The wheel keeps its own speed.
    p.sink.clear_injected();
    p.wheel(notch(0.0, 120.0));
    assert_eq!(p.scrolled(1), [notch(0.0, 120.0)]);

    set_feel(&p.controlled, Feel::default());
    assert_eq!(p.sink.keep_remainders_calls(), [true, false], "back to the system's own rounding");
    p.hand(-2.0, 0.0);
    p.expect_cursor(2250.5, 1600.0);
}

/// The speed changes while the hand is moving: what was applied stays, the rest has the new
/// speed, and the cursor does not jump.
#[test]
fn a_change_in_the_middle_of_a_movement_takes_effect_without_a_jump() {
    let p = pair("feel-mid", Os::Windows, Os::MacOs, Feel::default());
    for i in 0..600 {
        if i % 100 == 50 {
            let percent = if (i / 100) % 2 == 0 { 300.0 } else { 25.0 };
            set_feel(&p.controlled, Feel { pointer_speed: speed(percent), ..Feel::default() });
        }
        p.hand(if i % 2 == 0 { 2.0 } else { 1.0 }, 0.0);
        std::thread::sleep(Duration::from_micros(500));
    }
    std::thread::sleep(Duration::from_millis(100));
    let (_, x, y) = p.sink.cursor_pos();
    let moved = x - 2000.0;
    assert!((900.0 * 0.25..=900.0 * 3.0).contains(&moved) && y == 1500.0, "moved by {moved}");
    // No single step is larger than the hand's own travel at the highest speed could make it,
    // and none goes the other way.
    let steps: Vec<f64> = p
        .sink
        .injected()
        .iter()
        .filter_map(|e| match e {
            InjectedEvent::MoveRel { dx, .. } => Some(*dx),
            InjectedEvent::MoveAbs { .. } => panic!("the cursor was placed"),
            _ => None,
        })
        .collect();
    assert!(steps.iter().all(|dx| *dx >= 0.0) && (steps.iter().sum::<f64>() - moved).abs() < 1e-6);
}

#[test]
fn this_computers_own_mouse_and_wheel_are_never_changed() {
    let feel = Feel {
        pointer_speed: speed(300.0),
        scroll_speed: speed(300.0),
        reverse_wheel: true,
        reverse_touchpad: true,
    };
    let p = pair("feel-own", Os::Windows, Os::MacOs, feel);
    // Its own device reaches its own system: Seam does not take the event, and injects nothing.
    for i in 1..20 {
        let x = 2000.0 + f64::from(i);
        assert!(!p.sink.emit(CapturedEvent::Move { x, y: 1500.0, dx: 1.0, dy: 0.0 }));
        for ev in every_kind_of_scroll() {
            assert!(!p.sink.emit(CapturedEvent::Scroll(ev)));
        }
    }
    std::thread::sleep(Duration::from_millis(60));
    assert!(p.sink.injected().is_empty(), "{:?}", p.sink.injected());
    assert!(p.source.injected().iter().all(|e| !matches!(e, InjectedEvent::Scroll(_) | InjectedEvent::MoveRel { .. })));
}

#[test]
fn the_wheel_and_the_touchpad_scroll_by_the_set_speed_and_direction() {
    let p = pair("feel-scroll", Os::MacOs, Os::Windows, Feel { scroll_speed: speed(50.0), reverse_wheel: true, ..Feel::default() });
    let script = every_kind_of_scroll();
    for ev in &script {
        p.wheel(*ev);
    }
    let got = p.scrolled(script.len());
    for (arrived, injected) in script.iter().zip(&got) {
        let by = if arrived.device == PointerDevice::Mouse { -0.5 } else { 0.5 };
        let want = ScrollEvent {
            dx: if arrived.dx == 0.0 { 0.0 } else { arrived.dx * by },
            dy: if arrived.dy == 0.0 { 0.0 } else { arrived.dy * by },
            // Beginning, end and momentum of a gesture pass as they came.
            ..*arrived
        };
        assert!((injected.dx - want.dx).abs() < 1e-6 && (injected.dy - want.dy).abs() < 1e-6, "{injected:?} for {want:?}");
        assert_eq!(ScrollEvent { dx: 0.0, dy: 0.0, ..*injected }, ScrollEvent { dx: 0.0, dy: 0.0, ..want });
    }

    // The pointer's own settings were not touched.
    p.hand(10.0, 20.0);
    p.expect_cursor(2010.0, 1520.0);

    // Two hundred eighths of a notch at 25 %: the sum is exact.
    set_feel(&p.controlled, Feel { scroll_speed: speed(25.0), ..Feel::default() });
    p.sink.clear_injected();
    for _ in 0..200 {
        p.wheel(notch(0.0, 15.0));
    }
    let sum: f64 = p.scrolled(200).iter().map(|ev| f64::from(ev.dy)).sum();
    assert_eq!(sum, 200.0 * 15.0 * 0.25);
}

/// The setting is changed while a touchpad gesture runs: every event has either the old or the
/// new value, in that order, and the gesture keeps its beginning and its end.
#[test]
fn a_change_in_the_middle_of_a_scroll_keeps_the_gesture_whole() {
    let p = pair("feel-midscroll", Os::MacOs, Os::MacOs, Feel::default());
    p.wheel(pad(0.0, 4.0, ScrollPhase::Began, MomentumPhase::None));
    for i in 0..60 {
        if i == 30 {
            set_feel(&p.controlled, Feel { scroll_speed: speed(200.0), reverse_touchpad: true, ..Feel::default() });
        }
        p.wheel(pad(0.0, 4.0, ScrollPhase::Changed, MomentumPhase::None));
        std::thread::sleep(Duration::from_millis(1));
    }
    p.wheel(pad(0.0, 0.0, ScrollPhase::Ended, MomentumPhase::None));
    let got = p.scrolled(62);
    let turned = got.iter().position(|ev| ev.dy == -8.0).expect("the new setting took effect");
    assert!(got[..turned].iter().all(|ev| ev.dy == 4.0));
    assert!(got[turned..61].iter().all(|ev| ev.dy == -8.0));
    assert_eq!((got[0].phase, got[61].phase), (ScrollPhase::Began, ScrollPhase::Ended));
    assert_eq!(got[61].dy, 0.0);
}

#[test]
fn everything_held_is_released_when_the_emergency_keys_are_pressed() {
    let feel = Feel { pointer_speed: speed(60.0), scroll_speed: speed(300.0), reverse_wheel: true, reverse_touchpad: true };
    let p = pair("feel-emergency", Os::Windows, Os::MacOs, feel);
    let mut options = p.controlled.snapshot().options;
    // "By meaning" at the same time: the two are applied side by side.
    options.shortcut_translation = true;
    p.controlled.set_options(options);
    p.source.emit(CapturedEvent::Key { usage: hid::KEY_A, down: true });
    p.source.emit(CapturedEvent::Button { button: Button::Left, down: true });
    p.hand(50.0, 0.0);
    p.wheel(notch(0.0, 120.0));
    p.expect_cursor(2030.0, 1500.0);
    for usage in [hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_LEFT_SHIFT, hid::KEY_ESCAPE] {
        p.source.emit(CapturedEvent::Key { usage, down: true });
    }
    assert!(!p.source.is_grabbed(), "the hand has its own computer back");
    let nothing_held = || {
        p.sink.injected().iter().fold(0, |held, e| match e {
            InjectedEvent::Key { down, .. } | InjectedEvent::Button { down, .. } => held + if *down { 1 } else { -1 },
            _ => held,
        }) == 0
    };
    assert!(wait_until(WAIT, || p.sink.is_grabbed() && nothing_held()), "{:?}", p.sink.injected());
}

#[test]
fn shortcuts_by_meaning_work_beside_a_scaled_wheel() {
    let p = pair("feel-meaning", Os::Windows, Os::MacOs, Feel { scroll_speed: speed(200.0), reverse_wheel: true, ..Feel::default() });
    let mut options = p.controlled.snapshot().options;
    options.shortcut_translation = true;
    p.controlled.set_options(options);
    // Command held, wheel turned: zoom. It stays Ctrl, and the wheel is this computer's.
    p.source.emit(CapturedEvent::Key { usage: hid::KEY_LEFT_GUI, down: true });
    p.wheel(notch(0.0, 120.0));
    p.source.emit(CapturedEvent::Key { usage: hid::KEY_LEFT_GUI, down: false });
    let up = InjectedEvent::Key { usage: hid::KEY_LEFT_CONTROL, down: false };
    assert!(p.sink.wait_for_injected(WAIT, |e| e.contains(&up)), "{:?}", p.sink.injected());
    assert_eq!(
        p.sink.injected(),
        [
            InjectedEvent::Key { usage: hid::KEY_LEFT_CONTROL, down: true },
            InjectedEvent::Scroll(notch(0.0, -240.0)),
            up,
        ]
    );
}

#[test]
fn the_settings_stay_on_this_computer_and_survive_a_restart() {
    let feel = Feel { pointer_speed: speed(80.0), scroll_speed: speed(145.0), reverse_wheel: true, reverse_touchpad: false };
    let p = pair("feel-saved", Os::Windows, Os::MacOs, feel);
    std::thread::sleep(Duration::from_millis(150));
    assert!(p.mouse.snapshot().options.feel.is_default(), "the other computer has its own");
    assert_eq!(p.controlled.snapshot().options.feel, feel);

    let dir = p.dirs[0].clone();
    let id = p.controlled.snapshot().local.id;
    p.controlled.shutdown();
    let (mock, backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let again = Engine::start_with_backend(dir, backend, loopback_start_opts(id, "Controlled")).unwrap();
    assert_eq!(again.snapshot().options.feel, feel);
    assert_eq!(mock.keep_remainders_calls(), [true]);
    again.shutdown();
}

/// Settings written by an older Seam, by a newer one or by hand never stop the engine.
#[test]
fn saved_settings_that_are_old_or_bad_start_with_defaults_or_the_nearest_value() {
    let dir = temp_config_dir("feel-bad");
    let id = Uuid::new_v4();
    let start = || {
        let (_, backend) = MockPlatform::with_os(Os::MacOs, vec![display(1, 1920, 1080)]);
        Engine::start_with_backend(dir.clone(), backend, loopback_start_opts(id, "Old")).unwrap()
    };
    let engine = start();
    let mut options = engine.snapshot().options;
    options.corner_deadzone = 9;
    engine.set_options(options);
    engine.shutdown();
    let path = dir.join("config.json");
    let whole: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(whole["options"]["feel"]["pointerSpeed"], 100, "{whole}");

    for (saved, want) in [
        (None, Feel::default()),
        (Some(serde_json::json!(null)), Feel::default()),
        (Some(serde_json::json!("fast")), Feel::default()),
        (Some(serde_json::json!([3, 4])), Feel::default()),
        (
            Some(serde_json::json!({"pointerSpeed": 1e12, "scrollSpeed": -7, "reverseWheel": "no", "reverseTouchpad": true, "later": 1})),
            Feel { pointer_speed: speed(300.0), scroll_speed: speed(25.0), reverse_wheel: false, reverse_touchpad: true },
        ),
    ] {
        let mut file = whole.clone();
        let options = file["options"].as_object_mut().unwrap();
        match saved {
            Some(value) => options.insert("feel".into(), value),
            None => options.remove("feel"),
        };
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        let engine = start();
        let options = engine.snapshot().options;
        assert_eq!(options.feel, want, "{}", file["options"]["feel"]);
        assert_eq!(options.corner_deadzone, 9, "the other settings are kept");
        engine.shutdown();
    }
    let _ = std::fs::remove_dir_all(&dir);
}
