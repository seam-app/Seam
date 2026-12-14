//! The X11 backend against a real X server.
//!
//! These tests grab the keyboard and the pointer and move the pointer, so they never use the
//! session's own display: they run only on the server named by `SEAM_X11_TEST_DISPLAY`, which CI
//! points at a throw-away `Xvfb`. Without the variable each test returns at once, and with
//! `SEAM_REQUIRE_LINUX_TESTS=1` (set in CI) that is a failure instead, so a skipped test cannot
//! pass for one that ran.
//!
//! `Xvfb` has no physical devices. Capture is therefore fed through XTEST with its filter for
//! XTEST devices turned off; one test keeps the filter on and checks that Seam's own injection
//! is ignored.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use seam_proto::keymap::hid;
use seam_proto::Button;
use x11rb::connection::Connection;
use x11rb::protocol::xproto;
use x11rb::rust_connection::RustConnection;

use super::*;
use crate::BlockedEdge;

static SERVER: Mutex<()> = Mutex::new(());

/// An X server started without `-noreset` starts over when its last client leaves, and refuses
/// connections while it does. One connection that stays for the whole run prevents that between
/// two tests.
static STAY: std::sync::OnceLock<RustConnection> = std::sync::OnceLock::new();

const KEYCODE_A: u8 = 38;

fn test_display() -> Option<String> {
    match std::env::var("SEAM_X11_TEST_DISPLAY") {
        Ok(display) if !display.is_empty() => {
            STAY.get_or_init(|| connect(Some(&display)).expect("the test X server").0);
            Some(display)
        }
        _ => {
            assert!(
                std::env::var("SEAM_REQUIRE_LINUX_TESTS").is_err(),
                "SEAM_X11_TEST_DISPLAY is not set but the Linux tests are required"
            );
            eprintln!("skipped: SEAM_X11_TEST_DISPLAY is not set");
            None
        }
    }
}

fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

const WAIT: Duration = Duration::from_secs(3);

/// A second, independent client of the server: what another program sees.
struct Other {
    conn: RustConnection,
    root: xproto::Window,
}

impl Other {
    fn new(display: &str) -> Self {
        let (conn, root, _) = connect(Some(display)).expect("second connection");
        Self { conn, root }
    }

    /// Try to take the pointer and the keyboard as any program may. `true` means both were free.
    fn can_grab(&self) -> bool {
        let pointer = self
            .conn
            .grab_pointer(
                false,
                self.root,
                xproto::EventMask::NO_EVENT,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        let keyboard = self
            .conn
            .grab_keyboard(false, self.root, x11rb::CURRENT_TIME, xproto::GrabMode::ASYNC, xproto::GrabMode::ASYNC)
            .unwrap()
            .reply()
            .unwrap()
            .status;
        self.release();
        pointer == xproto::GrabStatus::SUCCESS && keyboard == xproto::GrabStatus::SUCCESS
    }

    fn hold_pointer(&self) {
        let status = self
            .conn
            .grab_pointer(
                false,
                self.root,
                xproto::EventMask::NO_EVENT,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        assert_eq!(status, xproto::GrabStatus::SUCCESS, "the test could not take the pointer itself");
    }

    fn release(&self) {
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
        self.conn.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
        self.conn.flush().unwrap();
        let _ = self.conn.get_input_focus().unwrap().reply();
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) {
        self.conn.xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, x, y, 0).unwrap();
        self.conn.flush().unwrap();
    }

    /// Relative movement, as a mouse produces it.
    fn mouse_move(&self, dx: i16, dy: i16) {
        self.fake(xproto::MOTION_NOTIFY_EVENT, 1, dx, dy);
    }

    fn key(&self, keycode: u8, down: bool) {
        self.fake(if down { xproto::KEY_PRESS_EVENT } else { xproto::KEY_RELEASE_EVENT }, keycode, 0, 0);
    }

    fn key_is_down(&self, keycode: u8) -> bool {
        let keys = self.conn.query_keymap().unwrap().reply().unwrap().keys;
        keys[usize::from(keycode / 8)] & (1 << (keycode % 8)) != 0
    }

    fn pointer(&self) -> (i16, i16) {
        let reply = self.conn.query_pointer(self.root).unwrap().reply().unwrap();
        (reply.root_x, reply.root_y)
    }

    fn left_button_is_down(&self) -> bool {
        let reply = self.conn.query_pointer(self.root).unwrap().reply().unwrap();
        reply.mask.contains(xproto::KeyButMask::BUTTON1)
    }
}

type Seen = Arc<Mutex<Vec<CapturedEvent>>>;

struct Rig {
    displays: X11Displays,
    capture: X11Capture,
    inject: X11Inject,
    seen: Seen,
    other: Other,
    display_id: u32,
}

impl Rig {
    /// `accept_xtest`: let capture see XTEST input, which stands in for a physical device.
    fn start(display: &str, accept_xtest: bool) -> Self {
        Self::start_with(display, accept_xtest, true)
    }

    fn start_with(display: &str, accept_xtest: bool, watchdog: bool) -> Self {
        let (displays, desktop) = X11Displays::new(Some(display)).expect("X11 monitors");
        let capture = X11Capture::new(Some(display), desktop.clone());
        let inject = X11Inject::with_watchdog(Some(display), desktop, watchdog).expect("X11 injection");
        let mut capture = if accept_xtest { capture.accept_xtest() } else { capture };
        let seen: Seen = Arc::default();
        let sink = seen.clone();
        capture
            .start(Box::new(move |event| {
                sink.lock().unwrap().push(event);
                false
            }))
            .expect("capture starts");
        let display_id = displays.list()[0].id;
        let rig = Self { displays, capture, inject, seen, other: Other::new(display), display_id };
        // Away from every edge, and settled before the test looks at events.
        rig.inject.move_abs(display_id, 400.0, 300.0);
        assert!(wait_until(WAIT, || rig.other.pointer() == (400, 300)));
        std::thread::sleep(Duration::from_millis(50));
        rig.seen.lock().unwrap().clear();
        rig
    }

    fn events(&self) -> Vec<CapturedEvent> {
        self.seen.lock().unwrap().clone()
    }

    fn moved(&self) -> (f64, f64) {
        self.events().iter().fold((0.0, 0.0), |sum, event| match event {
            CapturedEvent::Move { dx, dy, .. } => (sum.0 + dx, sum.1 + dy),
            _ => sum,
        })
    }

    fn saw(&self, wanted: CapturedEvent) -> bool {
        self.events().contains(&wanted)
    }

    fn moves(&self) -> usize {
        self.events().iter().filter(|e| matches!(e, CapturedEvent::Move { .. })).count()
    }

    /// Round trips to the server so far that asked where the pointer is, by capture and injection.
    fn pointer_queries(&self) -> u64 {
        self.inject.desktop.pointer_queries.load(Ordering::Relaxed)
    }
}

fn threads_of_this_process() -> usize {
    std::fs::read_dir("/proc/self/task").map(Iterator::count).unwrap_or(0)
}

/// Gone, or ended and only waiting to be collected.
fn process_ended(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with('Z')),
        Err(_) => true,
    }
}

#[test]
fn monitors_are_listed_with_one_primary() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (displays, _desktop) = X11Displays::new(Some(&display)).unwrap();
    let list = displays.list();
    assert!(!list.is_empty());
    assert_eq!(list.iter().filter(|d| d.primary).count(), 1);
    for d in &list {
        assert!(d.width > 0 && d.height > 0 && d.scale >= 1.0 && d.id != 0);
    }
}

#[test]
fn injected_motion_lands_exactly_and_reports_the_outer_edge() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, false);
    let id = rig.display_id;
    let width = f64::from(rig.displays.list()[0].width);

    rig.inject.move_abs(id, 100.0, 120.0);
    assert!(wait_until(WAIT, || rig.other.pointer() == (100, 120)));
    assert_eq!(rig.inject.cursor_pos(), (id, 100.0, 120.0));

    // Fractions of a pixel are kept between moves: 0.4 four times is 1.6 pixels.
    for _ in 0..4 {
        rig.inject.move_rel(0.4, 0.0);
    }
    let (_, x, _) = rig.inject.cursor_pos();
    assert!((x - 101.6).abs() < 1e-9, "x = {x}");
    assert!(wait_until(WAIT, || rig.other.pointer() == (102, 120)));

    let outcome = rig.inject.move_rel_checked(-5000.0, 0.0);
    assert_eq!((outcome.x, outcome.blocked), (0.0, Some(BlockedEdge::Left)));
    assert!(wait_until(WAIT, || rig.other.pointer() == (0, 120)));
    let outcome = rig.inject.move_rel_checked(50_000.0, 0.0);
    assert_eq!((outcome.x, outcome.blocked), (width - 1.0, Some(BlockedEdge::Right)));
    let outcome = rig.inject.move_rel_checked(-10.0, 5.0);
    assert_eq!((outcome.x, outcome.y, outcome.blocked), (width - 11.0, 125.0, None));

    // Something else moved the pointer: Seam takes the real place, not its memory.
    rig.other.fake(xproto::MOTION_NOTIFY_EVENT, 0, 300, 200);
    assert!(wait_until(WAIT, || rig.inject.cursor_pos() == (id, 300.0, 200.0)));
}

#[test]
fn capture_ignores_what_seam_itself_injects() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, false);

    rig.inject.move_rel(25.0, 10.0);
    rig.inject.key(hid::KEY_A, true);
    rig.inject.key(hid::KEY_A, false);
    rig.inject.button(Button::Left, true);
    rig.inject.button(Button::Left, false);
    rig.inject.wheel(0.0, 120.0, false);
    assert!(wait_until(WAIT, || rig.other.pointer() == (425, 310)), "the injection itself must work");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.events(), Vec::new(), "capture must not see Seam's own input");
}

#[test]
fn local_input_is_reported_once_with_its_movement() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, true);

    rig.other.mouse_move(7, -3);
    assert!(wait_until(WAIT, || !rig.events().is_empty()));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(rig.events(), vec![CapturedEvent::Move { x: 407.0, y: 297.0, dx: 7.0, dy: -3.0 }]);

    rig.seen.lock().unwrap().clear();
    rig.other.key(KEYCODE_A, true);
    rig.other.key(KEYCODE_A, false);
    rig.other.fake(xproto::BUTTON_PRESS_EVENT, 3, 0, 0);
    rig.other.fake(xproto::BUTTON_RELEASE_EVENT, 3, 0, 0);
    rig.other.fake(xproto::BUTTON_PRESS_EVENT, 5, 0, 0);
    rig.other.fake(xproto::BUTTON_RELEASE_EVENT, 5, 0, 0);
    assert!(wait_until(WAIT, || rig.events().len() >= 5));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        rig.events(),
        vec![
            CapturedEvent::Key { usage: hid::KEY_A, down: true },
            CapturedEvent::Key { usage: hid::KEY_A, down: false },
            CapturedEvent::Button { button: Button::Right, down: true },
            CapturedEvent::Button { button: Button::Right, down: false },
            wheel_event(0.0, -120.0),
        ]
    );
}

#[test]
fn pushing_against_the_edge_still_reports_movement() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, true);
    let width = f64::from(rig.displays.list()[0].width);

    rig.inject.move_abs(rig.display_id, width - 1.0, 300.0);
    std::thread::sleep(Duration::from_millis(100));
    rig.seen.lock().unwrap().clear();
    // The pointer cannot go further right, but the hand keeps pushing: the engine needs that
    // movement to decide a crossing.
    rig.other.mouse_move(12, 0);
    assert!(wait_until(WAIT, || !rig.events().is_empty()));
    assert_eq!(rig.events(), vec![CapturedEvent::Move { x: width - 1.0, y: 300.0, dx: 12.0, dy: 0.0 }]);
}

#[test]
fn a_grab_takes_input_from_other_programs_and_counts_every_pixel() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, true);
    assert!(rig.other.can_grab(), "nothing holds input before the grab");

    rig.capture.set_grab(true);
    assert!(!rig.other.can_grab(), "while Seam holds input no other program gets it");

    // Far more than the distance at which the hidden pointer is warped back, in both directions,
    // with warps landing in the middle of the stream.
    let mut expected = (0.0, 0.0);
    for step in 0..200 {
        let (dx, dy) = if step < 120 { (23, -7) } else { (-31, 11) };
        rig.other.mouse_move(dx, dy);
        expected.0 += f64::from(dx);
        expected.1 += f64::from(dy);
        // A hand does not move a screen's width in a millisecond; without a pause the pointer
        // would reach a screen edge before any program could react.
        if step % 4 == 0 {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(wait_until(WAIT, || rig.moved() == expected), "moved {:?}, expected {expected:?}", rig.moved());
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(rig.moved(), expected, "no movement may arrive twice");

    rig.other.key(KEYCODE_A, true);
    rig.other.key(KEYCODE_A, false);
    rig.other.fake(xproto::BUTTON_PRESS_EVENT, 1, 0, 0);
    rig.other.fake(xproto::BUTTON_RELEASE_EVENT, 1, 0, 0);
    rig.other.fake(xproto::BUTTON_PRESS_EVENT, 4, 0, 0);
    rig.other.fake(xproto::BUTTON_RELEASE_EVENT, 4, 0, 0);
    assert!(wait_until(WAIT, || rig.saw(wheel_event(0.0, 120.0))));
    let keys_and_buttons: Vec<_> =
        rig.events().into_iter().filter(|e| !matches!(e, CapturedEvent::Move { .. })).collect();
    assert_eq!(
        keys_and_buttons,
        vec![
            CapturedEvent::Key { usage: hid::KEY_A, down: true },
            CapturedEvent::Key { usage: hid::KEY_A, down: false },
            CapturedEvent::Button { button: Button::Left, down: true },
            CapturedEvent::Button { button: Button::Left, down: false },
            wheel_event(0.0, 120.0),
        ]
    );

    rig.capture.set_grab(false);
    assert!(rig.other.can_grab(), "input is free again after the grab");
    assert!(rig.capture.is_active());
}

#[test]
fn the_emergency_exit_frees_input_at_once() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, true);
    let chord = [
        keymap::hid_to_x11_keycode(hid::KEY_LEFT_CONTROL).unwrap(),
        keymap::hid_to_x11_keycode(hid::KEY_LEFT_ALT).unwrap(),
        keymap::hid_to_x11_keycode(hid::KEY_LEFT_SHIFT).unwrap(),
        keymap::hid_to_x11_keycode(hid::KEY_ESCAPE).unwrap(),
    ];

    // Two of the modifiers go down before the cursor crosses away, as a real hand may do it.
    rig.other.key(chord[0], true);
    rig.other.key(chord[1], true);
    assert!(wait_until(WAIT, || rig.events().len() == 2));
    rig.capture.set_grab(true);
    assert!(!rig.other.can_grab());
    rig.other.key(chord[2], true);
    rig.other.key(chord[3], true);
    assert!(wait_until(WAIT, || rig.saw(CapturedEvent::EmergencyRelease)));
    assert!(rig.other.can_grab(), "the backend lets go by itself, without waiting for the engine");
    assert!(
        !rig.saw(CapturedEvent::Key { usage: hid::KEY_ESCAPE, down: true }),
        "the Escape of the exit is not forwarded"
    );
    for keycode in chord {
        rig.other.key(keycode, false);
    }
    // And it works again afterwards.
    rig.capture.set_grab(true);
    assert!(!rig.other.can_grab());
    rig.capture.set_grab(false);
    assert!(rig.other.can_grab());
}

#[test]
fn a_refused_grab_calls_the_crossing_off() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, true);

    // Another program holds the pointer, as an open menu does.
    rig.other.hold_pointer();
    rig.capture.set_grab(true);
    assert!(wait_until(WAIT, || rig.saw(CapturedEvent::EmergencyRelease)));
    rig.other.release();
    assert!(rig.other.can_grab(), "Seam holds nothing after a refused grab");
    assert!(rig.capture.is_active());
}

#[test]
fn stopping_capture_frees_input() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let mut rig = Rig::start(&display, true);
    rig.capture.set_grab(true);
    assert!(!rig.other.can_grab());
    rig.capture.stop();
    assert!(rig.other.can_grab());
    assert!(!rig.capture.is_active());
    // A stopped capture refuses to grab.
    rig.capture.set_grab(true);
    assert!(rig.other.can_grab());
}

#[test]
fn dropping_the_injector_lets_go_of_held_keys() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, false);
    rig.inject.key(hid::KEY_A, true);
    assert!(wait_until(WAIT, || rig.other.key_is_down(KEYCODE_A)));
    let Rig { inject, other, .. } = rig;
    drop(inject);
    assert!(wait_until(WAIT, || !other.key_is_down(KEYCODE_A)));
}

/// Not a test of its own: the child process of the next test. It takes the grab, holds a key down
/// for another computer, says so and waits to be killed.
#[test]
#[ignore = "helper process of a_killed_seam_leaves_keyboard_and_mouse_usable"]
fn helper_hold_input_until_killed() {
    let Some(display) = test_display() else { return };
    let rig = Rig::start(&display, false);
    rig.capture.set_grab(true);
    rig.inject.key(hid::KEY_A, true);
    println!("holding");
    std::thread::sleep(Duration::from_secs(120));
}

#[test]
fn a_killed_seam_leaves_keyboard_and_mouse_usable() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let other = Other::new(&display);
    assert!(other.can_grab());

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "linux::x11::tests::helper_hold_input_until_killed", "--nocapture"])
        .env("SEAM_X11_TEST_DISPLAY", &display)
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the helper process");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = lines.by_ref().map_while(Result::ok).any(|line| line.contains("holding"));
    assert!(ready, "the helper never took the grab");
    assert!(!other.can_grab(), "the helper holds input");
    assert!(other.key_is_down(KEYCODE_A), "the helper holds a key down");

    // SIGKILL: no destructor, no handler, nothing of Seam runs after this.
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(wait_until(WAIT, || other.can_grab()), "the X server must end the grab of a dead client");
    // The server does not let go of the injected key. The release watchdog does, and it may
    // not need the repair at the next start for that.
    assert!(wait_until(WAIT, || !other.key_is_down(KEYCODE_A)), "no key may stay down");
    assert_eq!(heal(Some(&display)).unwrap(), 0, "a clean server needs no repair");
}

// ---------------------------------------------------------------------------
// Findings of the review of the Linux port (LNX-nn)
// ---------------------------------------------------------------------------

/// LNX-01. The receiver of captured events panics while this computer's input is held for another
/// one. The capture thread is gone after that, so nothing could ever let go: the thread's own
/// unwinding has to.
#[test]
fn a_panic_on_the_capture_thread_frees_input() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (_displays, capture, _inject) = backend(Some(&display)).expect("X11 backend");
    let mut capture = capture.accept_xtest();
    capture
        .start(Box::new(|event| {
            if matches!(event, CapturedEvent::Key { .. }) {
                panic!("the receiver of captured events failed (this panic is the test)");
            }
            false
        }))
        .expect("capture starts");
    let other = Other::new(&display);
    capture.set_grab(true);
    assert!(!other.can_grab(), "Seam holds input");

    other.key(KEYCODE_A, true);
    assert!(wait_until(WAIT, || other.can_grab()), "a dead capture thread must not keep the grab");
    assert!(wait_until(WAIT, || !capture.is_active()), "a dead capture thread is not an active capture");
    other.key(KEYCODE_A, false);
    // And nothing can be held through it afterwards.
    capture.set_grab(true);
    assert!(other.can_grab());
}

const SIGNALS: [(&str, i32); 4] =
    [("SIGKILL", libc::SIGKILL), ("SIGTERM", libc::SIGTERM), ("SIGINT", libc::SIGINT), ("SIGHUP", libc::SIGHUP)];

/// After Seam is gone, a key or a button it held for another computer may stay down for at most
/// this long. The measured time is printed by the test.
const RELEASE_BOUND: Duration = Duration::from_secs(1);

fn hold_key_and_button_until_ended(watchdog: bool) {
    let Some(display) = test_display() else { return };
    let rig = Rig::start_with(&display, false, watchdog);
    rig.capture.set_grab(true);
    rig.inject.key(hid::KEY_A, true);
    rig.inject.button(Button::Left, true);
    println!("holding {}", rig.inject.watchdog_pid().unwrap_or(0));
    std::thread::sleep(Duration::from_secs(120));
}

/// The child process of the next test: it holds the grab, a key and a mouse button, as Seam does
/// in the middle of a drag from another computer, and waits to be ended.
#[test]
#[ignore = "helper process of a_seam_ended_by_any_signal_leaves_nothing_held"]
fn helper_hold_key_and_button_until_ended() {
    hold_key_and_button_until_ended(true);
}

/// The same without the release watchdog: what the X server does on its own.
#[test]
#[ignore = "helper process of a_seam_ended_by_any_signal_leaves_nothing_held"]
fn helper_hold_key_and_button_without_watchdog() {
    hold_key_and_button_until_ended(false);
}

/// Starts a helper, waits until it holds input, ends it with `signal`. Returns whether the grab,
/// the key and the button were all free within [`RELEASE_BOUND`], how long that took, and the
/// process id of the helper's watchdog (0 without one).
fn end_a_holding_seam(display: &str, other: &Other, helper: &str, signal: i32) -> (bool, Duration, u32) {
    assert!(other.can_grab());
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", &format!("linux::x11::tests::{helper}"), "--nocapture"])
        .env("SEAM_X11_TEST_DISPLAY", display)
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the helper process");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let holding = lines.by_ref().map_while(Result::ok).find(|line| line.contains("holding"));
    let watchdog: u32 = holding
        .expect("the helper never took the grab")
        .rsplit(' ')
        .next()
        .and_then(|pid| pid.trim().parse().ok())
        .expect("the helper names its watchdog");
    assert!(!other.can_grab(), "the helper holds input");
    assert!(other.key_is_down(KEYCODE_A) && other.left_button_is_down(), "the helper holds a key and a button");

    // SAFETY: a signal to a child process this test started and has not waited for yet.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
    let ended = Instant::now();
    child.wait().unwrap();
    let free = wait_until(RELEASE_BOUND, || {
        other.can_grab() && !other.key_is_down(KEYCODE_A) && !other.left_button_is_down()
    });
    (free, ended.elapsed(), watchdog)
}

/// LNX-03. Seam ends in every way a process can end without running its own clean-up, while it
/// holds a key and a button down for another computer. Nothing is repaired by hand: whatever is
/// still down after [`RELEASE_BOUND`] is a failure. The first round runs without the watchdog
/// and must show the fault, so that a pass of the other rounds means something.
#[test]
fn a_seam_ended_by_any_signal_leaves_nothing_held() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let other = Other::new(&display);

    let (free, took, _) =
        end_a_holding_seam(&display, &other, "helper_hold_key_and_button_without_watchdog", libc::SIGKILL);
    let stuck = (other.key_is_down(KEYCODE_A), other.left_button_is_down());
    assert!(heal(Some(&display)).unwrap() >= 2, "the repair lets go of the key and the button");
    assert!(wait_until(WAIT, || !other.key_is_down(KEYCODE_A) && !other.left_button_is_down()));
    assert!(!free && stuck == (true, true), "without the watchdog the X server keeps both down: {stuck:?}");
    eprintln!("without the watchdog, SIGKILL: key and button still down after {took:?}");

    let mut failures = Vec::new();
    for (name, signal) in SIGNALS {
        let (free, took, watchdog) =
            end_a_holding_seam(&display, &other, "helper_hold_key_and_button_until_ended", signal);
        assert_ne!(watchdog, 0, "the helper has a watchdog");
        if free {
            eprintln!("{name}: grab, key and button free {took:?} after the signal");
        } else {
            failures.push(format!(
                "{name}: after {took:?} grab free: {}, key down: {}, button down: {}",
                other.can_grab(),
                other.key_is_down(KEYCODE_A),
                other.left_button_is_down()
            ));
            // Leave the server clean for the next round and the next test.
            let _ = heal(Some(&display));
            assert!(wait_until(WAIT, || !other.key_is_down(KEYCODE_A) && !other.left_button_is_down()));
        }
        if !wait_until(WAIT, || process_ended(watchdog)) {
            failures.push(format!("{name}: the watchdog process {watchdog} is still running"));
        }
    }
    assert!(failures.is_empty(), "input stayed held:\n{}", failures.join("\n"));
    assert_eq!(heal(Some(&display)).unwrap(), 0, "nothing is left to repair");
}

/// LNX-03. A normal end: the injector lets go itself, and its watchdog ends with it.
#[test]
fn the_watchdog_ends_when_the_injector_is_dropped() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, false);
    let watchdog = rig.inject.watchdog_pid().expect("the injector has a watchdog");
    assert!(!process_ended(watchdog));
    // A signal that would end Seam does not end the watchdog while Seam lives.
    // SAFETY: a signal to the watchdog process this test's injector started.
    assert_eq!(unsafe { libc::kill(watchdog as i32, libc::SIGTERM) }, 0);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!process_ended(watchdog), "the watchdog must outlive the signal that ends Seam");

    // Another program holds a key through XTEST (an on-screen keyboard with a latched modifier,
    // or the next injector already at work). A normal end of this injector must leave it alone.
    let Rig { inject, other, .. } = rig;
    other.key(KEYCODE_A, true);
    assert!(wait_until(WAIT, || other.key_is_down(KEYCODE_A)));
    drop(inject);
    assert!(wait_until(WAIT, || process_ended(watchdog)), "the watchdog outlived its injector");
    let kept = other.key_is_down(KEYCODE_A);
    other.key(KEYCODE_A, false);
    assert!(kept, "a watchdog whose injector ended normally must not release what others hold");
}

/// LNX-07. Keys typed while the grab is taken and given back all the time, as when the cursor
/// crosses between two computers while the user types. Every press and every release must reach
/// the receiver exactly once: none twice (the same key from two kinds of event), none lost.
#[test]
fn keys_typed_while_the_grab_changes_arrive_exactly_once() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, true);
    const PRESSES: usize = 400;
    let typing = std::sync::atomic::AtomicBool::new(true);
    let mut changes = 0u32;
    std::thread::scope(|scope| {
        let toggler = scope.spawn(|| {
            let mut changes = 0u32;
            let mut grab = false;
            while typing.load(Ordering::Acquire) {
                grab = !grab;
                rig.capture.set_grab(grab);
                changes += 1;
                std::thread::sleep(Duration::from_micros(700));
            }
            rig.capture.set_grab(false);
            changes
        });
        for index in 0..PRESSES {
            rig.other.key(KEYCODE_A, true);
            rig.other.key(KEYCODE_A, false);
            if index % 3 == 0 {
                std::thread::sleep(Duration::from_micros(300));
            }
        }
        typing.store(false, Ordering::Release);
        changes = toggler.join().unwrap();
    });
    let count = |down: bool| {
        rig.events().iter().filter(|e| **e == CapturedEvent::Key { usage: hid::KEY_A, down }).count()
    };
    wait_until(WAIT, || count(true) >= PRESSES && count(false) >= PRESSES);
    std::thread::sleep(Duration::from_millis(200));
    eprintln!("{PRESSES} presses during {changes} grab changes: {} presses and {} releases seen", count(true), count(false));
    assert!(changes > 20, "the grab must really change while the keys are typed");
    assert_eq!((count(true), count(false)), (PRESSES, PRESSES));
    assert!(!rig.saw(CapturedEvent::EmergencyRelease));
}

/// LNX-07. The three modifiers of the emergency exit were already down when Seam began to
/// listen, so Seam never saw them pressed. The Escape that arrives during the grab says which
/// modifiers are down, and that is enough.
#[test]
fn the_emergency_exit_works_with_modifiers_seam_never_saw_pressed() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let other = Other::new(&display);
    let modifiers = [
        keymap::hid_to_x11_keycode(hid::KEY_LEFT_CONTROL).unwrap(),
        keymap::hid_to_x11_keycode(hid::KEY_LEFT_ALT).unwrap(),
        keymap::hid_to_x11_keycode(hid::KEY_LEFT_SHIFT).unwrap(),
    ];
    for keycode in modifiers {
        other.key(keycode, true);
    }
    assert!(wait_until(WAIT, || modifiers.iter().all(|&keycode| other.key_is_down(keycode))));

    let rig = Rig::start(&display, true);
    rig.capture.set_grab(true);
    assert!(!rig.other.can_grab());
    let escape = keymap::hid_to_x11_keycode(hid::KEY_ESCAPE).unwrap();
    rig.other.key(escape, true);
    let released = wait_until(WAIT, || rig.saw(CapturedEvent::EmergencyRelease));
    rig.other.key(escape, false);
    for keycode in modifiers {
        other.key(keycode, false);
    }
    rig.capture.set_grab(false);
    assert!(released, "Ctrl+Alt+Shift+Esc must free input whatever Seam saw before");
}

/// LNX-14. The pointer already sits on the point where the hidden pointer waits when the grab
/// begins, so the warp to that point moves nothing. The first real movement must still count.
#[test]
fn a_grab_that_begins_on_the_park_point_counts_the_first_move() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, true);
    let first = rig.displays.list()[0].clone();
    let park = (f64::from(first.width) / 2.0, f64::from(first.height) / 2.0);
    rig.inject.move_abs(rig.display_id, park.0, park.1);
    assert!(wait_until(WAIT, || rig.other.pointer() == (park.0 as i16, park.1 as i16)));
    std::thread::sleep(Duration::from_millis(100));
    rig.seen.lock().unwrap().clear();

    rig.capture.set_grab(true);
    assert!(!rig.other.can_grab());
    std::thread::sleep(Duration::from_millis(50));
    rig.other.mouse_move(5, 0);
    let counted = wait_until(Duration::from_millis(500), || rig.moved() == (5.0, 0.0));
    rig.other.mouse_move(3, 2);
    assert!(wait_until(WAIT, || rig.moved().0 >= 3.0));
    std::thread::sleep(Duration::from_millis(100));
    let total = rig.moved();
    rig.capture.set_grab(false);
    assert!(counted && total == (8.0, 2.0), "moved (5, 0) then (3, 2), counted {total:?}");
}

/// LNX-05, a measurement and not a pass or fail: what one question to the X server costs, and
/// what a burst of movement costs from the first event to the last one received.
#[test]
fn measure_the_cost_of_asking_the_server_where_the_pointer_is() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    const MOVES: usize = 2000;
    {
        let rig = Rig::start(&display, true);
        let mut times: Vec<Duration> = (0..5000)
            .map(|_| {
                let asked = Instant::now();
                let _ = rig.other.pointer();
                asked.elapsed()
            })
            .collect();
        times.sort();
        eprintln!(
            "one pointer query: median {:?}, 99th percentile {:?}, slowest {:?}",
            times[times.len() / 2],
            times[times.len() * 99 / 100],
            times[times.len() - 1]
        );

        let queries = rig.pointer_queries();
        let started = Instant::now();
        for index in 0..MOVES {
            // Left and right in turn, so the pointer stays away from the edges.
            rig.other.mouse_move(if index % 2 == 0 { 3 } else { -3 }, 0);
        }
        let sent = started.elapsed();
        assert!(wait_until(WAIT, || rig.moves() >= MOVES), "only {} of {MOVES} moves arrived", rig.moves());
        eprintln!(
            "{MOVES} captured moves: sent in {sent:?}, all received after {:?}, {} pointer queries",
            started.elapsed(),
            rig.pointer_queries() - queries
        );
    }
    // Capture that ignores XTEST, as in real use: the injector's own moves are not this
    // computer's devices moving.
    let rig = Rig::start(&display, false);
    let queries = rig.pointer_queries();
    let started = Instant::now();
    for index in 0..MOVES {
        rig.inject.move_rel(if index % 2 == 0 { 3.0 } else { -3.0 }, 0.0);
    }
    eprintln!(
        "{MOVES} injected relative moves took {:?}, {} pointer queries",
        started.elapsed(),
        rig.pointer_queries() - queries
    );
}

/// LNX-05. A stream of movement in the middle of a display does not ask the server where the
/// pointer is for every event, and still reports the right place and every bit of movement.
#[test]
fn a_stream_of_moves_does_not_ask_the_server_for_each_one() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    const MOVES: usize = 1000;
    {
        let rig = Rig::start(&display, true);
        let queries = rig.pointer_queries();
        let mut expected = (0.0, 0.0);
        for index in 0..MOVES {
            let (dx, dy) = match index % 4 {
                0 => (5, 2),
                1 => (-3, 1),
                2 => (-4, -2),
                _ => (3, -1),
            };
            rig.other.mouse_move(dx, dy);
            expected.0 += f64::from(dx);
            expected.1 += f64::from(dy);
        }
        assert!(wait_until(WAIT, || rig.moves() >= MOVES), "only {} of {MOVES} moves arrived", rig.moves());
        let asked = rig.pointer_queries() - queries;
        assert_eq!(rig.moved(), expected, "every bit of movement is reported");
        assert!(asked < MOVES as u64 / 10, "{asked} pointer queries for {MOVES} moves");
        // The place reported with the last move is where the pointer really is.
        let Some(CapturedEvent::Move { x, y, .. }) = rig.events().last().copied() else { panic!("no move") };
        let real = rig.other.pointer();
        assert!(
            (x - f64::from(real.0)).abs() < 1.0 && (y - f64::from(real.1)).abs() < 1.0,
            "reported ({x}, {y}), the pointer is at {real:?}"
        );
    }
    {
        let rig = Rig::start(&display, false);
        let queries = rig.pointer_queries();
        for index in 0..MOVES {
            rig.inject.move_rel(if index % 2 == 0 { 3.0 } else { -3.0 }, 0.0);
        }
        let asked = rig.pointer_queries() - queries;
        assert!(wait_until(WAIT, || rig.other.pointer() == (400, 300)));
        assert!(asked <= 20, "{asked} pointer queries for {MOVES} injected moves");
    }
}

/// LNX-05. Not asking must not make the injector blind: when this computer's own mouse moves the
/// pointer in the middle of a stream from another computer, the next move starts from where the
/// pointer really is.
#[test]
fn the_injector_notices_that_the_local_mouse_moved_the_pointer() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    // Capture takes XTEST input as a real device here, so the other client is the local mouse.
    let rig = Rig::start(&display, true);
    rig.inject.move_rel(10.0, 0.0);
    assert!(wait_until(WAIT, || rig.other.pointer() == (410, 300)));
    std::thread::sleep(Duration::from_millis(150));
    rig.inject.move_rel(1.0, 0.0);
    rig.seen.lock().unwrap().clear();
    rig.other.mouse_move(50, 20);
    assert!(wait_until(WAIT, || rig.moves() >= 1), "capture saw the local mouse");
    // At once, well inside the time in which the injector trusts its own memory.
    let outcome = rig.inject.move_rel_checked(1.0, 0.0);
    assert_eq!((outcome.x, outcome.y), (462.0, 320.0));
    assert!(wait_until(WAIT, || rig.other.pointer() == (462, 320)));
}

/// LNX-15. An entry on a display that does not exist is refused, so the engine can recover
/// instead of clicking where the pointer was never put.
#[test]
fn an_entry_on_a_display_that_is_not_there_is_refused() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start(&display, false);
    assert!(rig.inject.place_entry(rig.display_id, 200.0, 150.0));
    assert!(wait_until(WAIT, || rig.other.pointer() == (200, 150)));
    assert!(!rig.inject.place_entry(rig.display_id.wrapping_add(7), 10.0, 10.0));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(rig.other.pointer(), (200, 150), "a refused entry does not move the pointer");
    assert!(rig.inject.input_ready());
}

/// LNX-17. Dropping the monitor list ends its watcher thread and closes its connection.
#[test]
fn dropping_the_monitor_list_ends_its_thread() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let before = threads_of_this_process();
    for _ in 0..20 {
        let (displays, _desktop) = X11Displays::new(Some(&display)).unwrap();
        assert!(!displays.list().is_empty());
    }
    assert!(wait_until(WAIT, || threads_of_this_process() <= before), "{} threads before, {} after", before, threads_of_this_process());
}
