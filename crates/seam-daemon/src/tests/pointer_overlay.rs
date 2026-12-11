//! When the engine arms the platform's pointer overlay (the cursor drawn by Seam on a computer
//! without a pointing device) and that every way out disarms it. The mock only records the calls:
//! no window, cursor or system setting is touched.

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
    /// A creates the Space and holds the cursor; B joins and is grabbed. A is left of B.
    fn new() -> Self {
        let a_id = Uuid::from_u128(901);
        let b_id = Uuid::from_u128(902);
        let dir_a = temp_config_dir("overlay-a");
        let dir_b = temp_config_dir("overlay-b");
        let (mock_a, back_a) = MockPlatform::with_os(Os::MacOs, vec![display(1, 800, 600)]);
        let (mock_b, back_b) = MockPlatform::with_os(Os::Windows, vec![display(2, 800, 600)]);
        let opts = |id, name| EngineStartOptions {
            // These add several computers in a row; joining that closes by itself has its own tests.
            auto_close_joins: false,
            permission_poll_interval: Duration::from_millis(60),
            ..loopback_start_opts(id, name)
        };
        let a = Engine::start_with_backend(dir_a.clone(), back_a, opts(a_id, "with-mouse")).unwrap();
        let b = Engine::start_with_backend(dir_b.clone(), back_b, opts(b_id, "no-mouse")).unwrap();

        // Alone, nobody can drive this computer: the overlay is never armed.
        std::thread::sleep(Duration::from_millis(200));
        assert!(mock_a.pointer_overlay_calls().is_empty());
        assert!(mock_b.pointer_overlay_calls().is_empty());

        let code = a.create_space("Overlay", None).unwrap();
        b.join_space_at(&code, None, &[a.listen_addr().unwrap()])
            .unwrap();
        assert!(wait_until(WAIT, || a.snapshot().peers.iter().any(|p| p.online)
            && b.snapshot().active_host == a_id
            && mock_b.is_grabbed()));
        // The join may still be settling the layout; an Apply over a changed layout is refused
        // by design, so place the screens the way a user would: look again and apply again.
        assert!(wait_until(WAIT, || {
            let mut layout = a.snapshot().layout;
            for p in &mut layout.placements {
                p.gx = if p.host == a_id { 0 } else { 800 };
                p.gy = 0;
            }
            layout.placements.len() == 2 && a.set_layout(layout).is_ok()
        }));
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

    /// A's mouse crosses the shared edge onto B.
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
}

/// `(event, reason)` of every row in a computer's `pointer-overlay.tsv`; empty without a file.
fn overlay_trail(dir: &std::path::Path) -> Vec<(String, String)> {
    let path = dir.join(crate::overlay_diagnostics::FILE_NAME);
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    if !content.ends_with('\n') {
        return Vec::new(); // A row is being written right now.
    }
    let mut lines = content.lines();
    // The writer thread may have created the file and not written to it yet.
    let Some(first) = lines.next() else {
        return Vec::new();
    };
    assert_eq!(first, crate::overlay_diagnostics::header().trim_end());
    lines
        .map(|row| {
            let cols: Vec<&str> = row.split('\t').collect();
            assert_eq!(cols.len(), crate::overlay_diagnostics::COLUMNS.len(), "{row:?}");
            (cols[1].to_string(), cols[2].to_string())
        })
        .collect()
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
fn overlay_is_armed_only_on_the_computer_that_holds_the_cursor() {
    let p = Pair::new();

    // A holds the cursor and B could drive it: armed on A. B is grabbed: never armed.
    assert!(wait_until(WAIT, || p.mock_a.pointer_overlay_armed()));
    assert!(p.mock_b.pointer_overlay_calls().is_empty());

    // The cursor crosses onto B: armed on B at once, disarmed on A.
    p.cross_to_b();
    assert!(wait_until(WAIT, || p.mock_b.pointer_overlay_armed()));
    assert!(wait_until(WAIT, || !p.mock_a.pointer_overlay_armed()));
    assert_eq!(p.mock_b.pointer_overlay_calls(), vec![true]);
    assert_eq!(p.mock_a.pointer_overlay_calls(), vec![true, false]);

    // Driving B from A forwards motion, keys and clicks without touching the overlay again.
    p.mock_b.clear_injected();
    for _ in 0..50 {
        assert!(p.mock_a.emit(CapturedEvent::Move {
            x: 400.0,
            y: 300.0,
            dx: 2.0,
            dy: 1.0,
        }));
    }
    assert!(p.mock_a.emit(CapturedEvent::Button {
        button: Button::Left,
        down: true,
    }));
    assert!(p.mock_a.emit(CapturedEvent::Button {
        button: Button::Left,
        down: false,
    }));
    assert!(p.mock_b.wait_for_injected(WAIT, |evs| evs.contains(&InjectedEvent::Button {
        button: Button::Left,
        down: false,
    })));
    std::thread::sleep(Duration::from_millis(200)); // Several safety-loop ticks.
    assert_eq!(p.mock_b.pointer_overlay_calls(), vec![true]);
    assert_eq!(p.mock_a.pointer_overlay_calls(), vec![true, false]);

    // Injected motion carries the cursor back over the edge to A: B disarms, A arms again.
    p.mock_b.set_cursor_pos(2, 5.0, 300.0);
    assert!(p.mock_a.emit(CapturedEvent::Move {
        x: 400.0,
        y: 300.0,
        dx: -50.0,
        dy: 0.0,
    }));
    assert!(wait_until(WAIT, || p.a.snapshot().active_host == p.a_id
        && p.mock_b.is_grabbed()
        && !p.mock_a.is_grabbed()));
    assert!(wait_until(WAIT, || !p.mock_b.pointer_overlay_armed()));
    assert!(wait_until(WAIT, || p.mock_a.pointer_overlay_armed()));
    assert_eq!(p.mock_b.pointer_overlay_calls(), vec![true, false]);
}

#[test]
fn emergency_release_elsewhere_disarms_the_overlay_here() {
    let p = Pair::new();
    p.cross_to_b();
    assert!(wait_until(WAIT, || p.mock_b.pointer_overlay_armed()));

    // Ctrl+Alt+Shift+Esc on A: the cursor returns to A exactly as before, and B stops drawing.
    assert!(!p.mock_a.emit(CapturedEvent::EmergencyRelease));
    assert!(!p.mock_a.is_grabbed());
    assert!(wait_until(WAIT, || p.b.snapshot().active_host == p.a_id));
    assert!(wait_until(WAIT, || !p.mock_b.pointer_overlay_armed()));
    assert!(wait_until(WAIT, || p.mock_a.pointer_overlay_armed()));
}

#[test]
fn blocked_input_disarms_the_overlay() {
    let p = Pair::new();
    p.cross_to_b();
    assert!(wait_until(WAIT, || p.mock_b.pointer_overlay_armed()));

    // B locks its screen: remote input is refused there, so nothing may be drawn.
    p.mock_b.block_input(InputBlock::Lock, true);
    assert!(wait_until(WAIT, || !p.mock_b.pointer_overlay_armed()));
}

#[test]
fn losing_the_last_peer_disarms_the_overlay() {
    let p = Pair::new();
    p.cross_to_b();
    assert!(wait_until(WAIT, || p.mock_b.pointer_overlay_armed()));

    // The driving computer goes away: B keeps the cursor but nobody can drive it.
    p.a.shutdown();
    assert!(wait_until(WAIT, || !p.mock_b.pointer_overlay_armed()));
    assert_eq!(p.mock_b.pointer_overlay_calls(), vec![true, false]);

    // The Windows computer's trail says what happened and why, in order. A Mac writes none.
    let pair = |e: &str, r: &str| (e.to_string(), r.to_string());
    let expected = vec![pair("armed", "cursor_here"), pair("disarmed", "no_peer")];
    assert!(
        wait_until(WAIT, || overlay_trail(&p.dir_b) == expected),
        "{:?}",
        overlay_trail(&p.dir_b)
    );
    assert!(overlay_trail(&p.dir_a).is_empty());
}

#[test]
fn the_trail_names_the_reason_for_each_disarm() {
    let p = Pair::new();
    p.cross_to_b();
    assert!(wait_until(WAIT, || p.mock_b.pointer_overlay_armed()));

    // Locked: disarmed for a block. Unlocked: the cursor went home meanwhile, so not armed.
    p.mock_b.block_input(InputBlock::Lock, true);
    assert!(wait_until(WAIT, || !p.mock_b.pointer_overlay_armed()));
    p.b.shutdown();

    let trail = overlay_trail(&p.dir_b);
    assert_eq!(trail[0], ("armed".to_string(), "cursor_here".to_string()));
    assert_eq!(trail[1].0, "disarmed");
    assert!(
        matches!(trail[1].1.as_str(), "input_blocked" | "cursor_elsewhere"),
        "{trail:?}"
    );
    assert_eq!(trail.len(), 2, "{trail:?}");
}


#[test]
fn leaving_the_space_and_shutdown_disarm_the_overlay() {
    let p = Pair::new();
    p.cross_to_b();
    assert!(wait_until(WAIT, || p.mock_b.pointer_overlay_armed()));

    p.b.leave_space();
    assert!(wait_until(WAIT, || !p.mock_b.pointer_overlay_armed()));

    // A holds the cursor again only once it notices; whatever its state, shutdown ends disarmed.
    p.a.shutdown();
    assert!(!p.mock_a.pointer_overlay_armed());
}

#[test]
fn shutdown_while_armed_disarms_before_returning() {
    let p = Pair::new();
    p.cross_to_b();
    assert!(wait_until(WAIT, || p.mock_b.pointer_overlay_armed()));

    p.b.shutdown();
    assert_eq!(p.mock_b.pointer_overlay_calls(), vec![true, false]);
}
