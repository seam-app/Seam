//! The virtual input devices against a real kernel.
//!
//! These tests create input devices, so they run only where `SEAM_UINPUT_TEST=1` says that is
//! wanted: the CI runner, which opens `/dev/uinput` and the event nodes to the test user. Nothing
//! reads the devices there except the tests (the runner has no desktop). Two readers are used:
//! the raw event node, for the exact values the kernel hands on, and `libinput debug-events`, the
//! library every Wayland compositor reads input through, for what a compositor is told: which
//! kind of device this is, and that a held key is released when Seam exits or is killed. Where a
//! compositor then puts the pointer is not tested here.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use evdev::Device;
use seam_proto::keymap::hid;

use super::*;
use crate::BlockedEdge;

const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const KEY_A: u16 = 30;
const WAIT: Duration = Duration::from_secs(5);

fn enabled() -> bool {
    if std::env::var("SEAM_UINPUT_TEST").is_ok_and(|v| v == "1") {
        return true;
    }
    assert!(
        std::env::var("SEAM_REQUIRE_LINUX_TESTS").is_err(),
        "SEAM_UINPUT_TEST is not set but the Linux tests are required"
    );
    eprintln!("skipped: SEAM_UINPUT_TEST is not 1");
    false
}

fn two_displays() -> DisplaySource {
    let display = |id, name: &str, local_x, width, height, primary| DisplayInfo {
        id,
        name: name.into(),
        local_x,
        local_y: 0,
        width,
        height,
        scale: 1.0,
        primary,
    };
    let list = vec![display(1, "A", 0, 1920, 1080, true), display(2, "B", 1920, 1280, 1024, false)];
    Arc::new(move || list.clone())
}

fn event_node(device: &mut VirtualDevice) -> PathBuf {
    let deadline = Instant::now() + WAIT;
    loop {
        let found = device
            .enumerate_dev_nodes_blocking()
            .ok()
            .and_then(|mut nodes| nodes.find_map(|node| node.ok().filter(|p| p.to_string_lossy().contains("event"))));
        if let Some(path) = found {
            return path;
        }
        assert!(Instant::now() < deadline, "the kernel made no event node for the device");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Open the event node as any reader (a compositor) would. udev sets its permissions a moment
/// after the kernel creates it.
fn open_reader(path: &PathBuf) -> Device {
    let deadline = Instant::now() + WAIT;
    loop {
        match Device::open(path) {
            Ok(device) => {
                device.set_nonblocking(true).unwrap();
                return device;
            }
            Err(error) => {
                assert!(Instant::now() < deadline, "cannot open the event node: {error}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Events other than the report separators, as `(type, code, value)`, until `count` arrived.
fn read(device: &mut Device, count: usize) -> Vec<(u16, u16, i32)> {
    let deadline = Instant::now() + WAIT;
    let mut seen = Vec::new();
    while seen.len() < count && Instant::now() < deadline {
        match device.fetch_events() {
            Ok(events) => {
                seen.extend(events.filter(|e| e.event_type().0 != 0).map(|e| (e.event_type().0, e.code(), e.value())));
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
    seen
}

/// Wait for the kernel to take the event node away: the device is gone.
fn wait_removed(path: &std::path::Path) -> bool {
    let deadline = Instant::now() + WAIT;
    while path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    !path.exists()
}

/// `libinput debug-events` on every input device of the machine, its lines collected as they come.
struct Libinput {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Libinput {
    fn start() -> Option<Self> {
        // `stdbuf` keeps the output line by line although it goes to a pipe.
        let spawned = Command::new("stdbuf")
            .args(["-oL", "libinput", "debug-events", "--show-keycodes"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                assert!(std::env::var("SEAM_REQUIRE_LINUX_TESTS").is_err(), "libinput is required: {error}");
                eprintln!("skipped: libinput debug-events is not installed");
                return None;
            }
        };
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = lines.clone();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                sink.lock().unwrap().push(line);
            }
        });
        Some(Self { child, lines })
    }

    /// Wait for a line about the device at `node` that contains every one of `parts`.
    fn saw(&self, node: &std::path::Path, parts: &[&str]) -> bool {
        // The first column is the node's name, padded: "event7 " does not match "event70".
        let name = format!("{} ", node.file_name().unwrap().to_string_lossy());
        let deadline = Instant::now() + WAIT * 2;
        loop {
            let found = self
                .lines
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains(&name) && parts.iter().all(|part| line.contains(part)));
            if found || Instant::now() >= deadline {
                if !found {
                    eprintln!("libinput said:\n{}", self.lines.lock().unwrap().join("\n"));
                }
                return found;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Libinput {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn udev_properties(path: &PathBuf) -> Option<String> {
    let _ = Command::new("udevadm").args(["settle", "--timeout=5"]).status();
    let output = Command::new("udevadm").args(["info", "--query=property", "--name"]).arg(path).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.contains("ID_INPUT=1").then_some(text)
}

#[test]
fn the_devices_are_a_pointer_and_a_keyboard_to_the_system() {
    if !enabled() {
        return;
    }
    let inject = UinputInject::new(two_displays()).expect("create the virtual devices");
    let (pointer_node, keyboard_node) = {
        let mut state = inject.lock();
        (event_node(&mut state.pointer), event_node(&mut state.keyboard))
    };
    let pointer = open_reader(&pointer_node);
    let keyboard = open_reader(&keyboard_node);

    let buttons = pointer.supported_keys().expect("the pointer has buttons");
    assert!(buttons.contains(KeyCode::new(0x110)), "left button");
    assert!(buttons.contains(KeyCode::new(0x114)), "forward button");
    // Neither a touch screen nor a pen: either would make a compositor treat it as one.
    assert!(!buttons.contains(KeyCode::new(0x14a)) && !buttons.contains(KeyCode::new(0x140)));
    assert_eq!(pointer.properties().iter().count(), 0);
    let axes = pointer.supported_absolute_axes().expect("the pointer has absolute axes");
    assert!(axes.contains(AbsoluteAxisCode::ABS_X) && axes.contains(AbsoluteAxisCode::ABS_Y));
    let info = pointer.get_abs_state().unwrap();
    assert_eq!((info[0].minimum, info[0].maximum, info[1].maximum), (0, ABS_AXIS_MAX, ABS_AXIS_MAX));

    let keys = keyboard.supported_keys().expect("the keyboard has keys");
    for &(code, _) in EVDEV_HID_TABLE {
        assert!(keys.contains(KeyCode::new(code)), "key {code}");
    }
    assert!(keyboard.supported_absolute_axes().is_none());

    // What udev tells libinput and the compositors about the two devices.
    match (udev_properties(&pointer_node), udev_properties(&keyboard_node)) {
        (Some(pointer), Some(keyboard)) => {
            assert!(pointer.contains("ID_INPUT_MOUSE=1"), "udev does not see a mouse:\n{pointer}");
            assert!(!pointer.contains("ID_INPUT_TABLET=1") && !pointer.contains("ID_INPUT_TOUCHSCREEN=1"));
            assert!(keyboard.contains("ID_INPUT_KEYBOARD=1"), "udev does not see a keyboard:\n{keyboard}");
        }
        _ => assert!(
            std::env::var("SEAM_REQUIRE_LINUX_TESTS").is_err(),
            "udev has no classification for the devices"
        ),
    }
}

#[test]
fn positions_keys_buttons_and_wheel_reach_the_kernel() {
    if !enabled() {
        return;
    }
    let inject = UinputInject::new(two_displays()).expect("create the virtual devices");
    let (pointer_node, keyboard_node) = {
        let mut state = inject.lock();
        (event_node(&mut state.pointer), event_node(&mut state.keyboard))
    };
    let mut pointer = open_reader(&pointer_node);
    let mut keyboard = open_reader(&keyboard_node);

    // Before anything placed it, Seam's pointer is the middle of the primary display.
    assert_eq!(inject.cursor_pos(), (1, 960.0, 540.0));

    // (10, 20) on the second display is (1930, 20) of a desktop 3200 wide and 1080 high.
    assert!(inject.place_entry(2, 10.0, 20.0));
    assert_eq!(read(&mut pointer, 2), vec![(EV_ABS, 0, 39536), (EV_ABS, 1, 1244)]);
    assert_eq!(inject.cursor_pos(), (2, 10.0, 20.0));

    let outcome = inject.move_rel_checked(5.0, 0.0);
    assert_eq!((outcome.display_id, outcome.x, outcome.y, outcome.blocked), (2, 15.0, 20.0, None));
    assert_eq!(read(&mut pointer, 1), vec![(EV_ABS, 0, 39638)]);

    // Across the seam between the displays, then against the outer left edge.
    let outcome = inject.move_rel_checked(-20.0, 0.0);
    assert_eq!((outcome.display_id, outcome.x, outcome.blocked), (1, 1915.0, None));
    let outcome = inject.move_rel_checked(-99_999.0, 0.0);
    assert_eq!((outcome.display_id, outcome.x, outcome.blocked), (1, 0.0, Some(BlockedEdge::Left)));
    assert_eq!(read(&mut pointer, 2), vec![(EV_ABS, 0, 39229), (EV_ABS, 0, 10)]);

    assert!(!inject.place_entry(99, 1.0, 1.0), "an unknown display is refused");

    // LNX-16. The pointer comes back from another computer to the very point Seam reported
    // last. The kernel hands on only values that changed, so without a step aside nothing would
    // reach the compositor and the pointer would stay where the local mouse left it.
    assert!(inject.place_entry(1, 0.0, 20.0));
    assert_eq!(read(&mut pointer, 2), vec![(EV_ABS, 0, 11), (EV_ABS, 0, 10)]);
    // A move within the stream does not need it: the pointer is where Seam put it. That nothing
    // is reported for it shows in the button events below being the next ones read.
    let outcome = inject.move_rel_checked(0.0, 0.0);
    assert_eq!((outcome.display_id, outcome.x, outcome.y), (1, 0.0, 20.0));

    inject.key(hid::KEY_A, true);
    inject.key(hid::KEY_A, false);
    assert_eq!(read(&mut keyboard, 2), vec![(EV_KEY, KEY_A, 1), (EV_KEY, KEY_A, 0)]);

    inject.button(Button::Right, true);
    inject.button(Button::Right, false);
    assert_eq!(read(&mut pointer, 2), vec![(EV_KEY, 0x111, 1), (EV_KEY, 0x111, 0)]);

    // One notch: 120 fine units and one whole notch. Ten trackpad pixels: fine units only.
    inject.wheel(0.0, 120.0, false);
    assert_eq!(read(&mut pointer, 2), vec![(EV_REL, 0x0b, 120), (EV_REL, 0x08, 1)]);
    inject.wheel(-10.0, 0.0, true);
    assert_eq!(read(&mut pointer, 1), vec![(EV_REL, 0x0c, -30)]);
    assert!(inject.input_ready());

    // A normal exit removes both devices. A reader cannot be relied on to see the release that
    // is written first: the kernel refuses reads from a removed device, queued events included.
    // What a compositor is told is checked through libinput below.
    inject.key(hid::KEY_LEFT_SHIFT, true);
    assert_eq!(read(&mut keyboard, 1), vec![(EV_KEY, 42, 1)]);
    drop(inject);
    assert!(wait_removed(&keyboard_node) && wait_removed(&pointer_node), "the devices outlived Seam");
}

/// Through libinput, as a Wayland compositor reads input: the pointer is a pointer that reports
/// absolute positions, the keyboard is a keyboard, and a key still held when Seam exits is
/// reported released.
#[test]
fn a_compositors_input_library_sees_a_pointer_a_keyboard_and_the_release_on_exit() {
    if !enabled() {
        return;
    }
    let Some(libinput) = Libinput::start() else { return };
    let inject = UinputInject::new(two_displays()).expect("create the virtual devices");
    let (pointer_node, keyboard_node) = {
        let mut state = inject.lock();
        (event_node(&mut state.pointer), event_node(&mut state.keyboard))
    };
    assert!(libinput.saw(&pointer_node, &["DEVICE_ADDED", POINTER_NAME]), "libinput ignored the pointer");
    assert!(libinput.saw(&keyboard_node, &["DEVICE_ADDED", KEYBOARD_NAME]), "libinput ignored the keyboard");

    assert!(inject.place_entry(2, 10.0, 20.0));
    assert!(libinput.saw(&pointer_node, &["POINTER_MOTION_ABSOLUTE"]), "no absolute pointer motion");
    inject.button(Button::Left, true);
    inject.button(Button::Left, false);
    assert!(libinput.saw(&pointer_node, &["POINTER_BUTTON", "BTN_LEFT", "pressed"]));
    assert!(libinput.saw(&pointer_node, &["POINTER_BUTTON", "BTN_LEFT", "released"]));
    inject.wheel(0.0, 120.0, false);
    assert!(libinput.saw(&pointer_node, &["POINTER_SCROLL_WHEEL"]), "no wheel scroll");

    inject.key(hid::KEY_A, true);
    assert!(libinput.saw(&keyboard_node, &["KEYBOARD_KEY", "KEY_A (30) pressed"]));
    inject.key(hid::KEY_LEFT_SHIFT, true);
    assert!(libinput.saw(&keyboard_node, &["KEYBOARD_KEY", "KEY_LEFTSHIFT (42) pressed"]));
    drop(inject);
    assert!(libinput.saw(&keyboard_node, &["KEYBOARD_KEY", "KEY_A (30) released"]), "A stayed down");
    assert!(libinput.saw(&keyboard_node, &["KEYBOARD_KEY", "KEY_LEFTSHIFT (42) released"]), "Shift stayed down");
    assert!(libinput.saw(&keyboard_node, &["DEVICE_REMOVED"]));
}

/// Not a test of its own: the child process of the next test. It holds a key down on the virtual
/// keyboard and a button on the virtual pointer, says which devices those are and waits to be
/// killed.
#[test]
#[ignore = "helper process of a_killed_seam_releases_the_keys_it_held"]
fn helper_hold_a_key_until_killed() {
    if !enabled() {
        return;
    }
    let inject = UinputInject::new(two_displays()).expect("create the virtual devices");
    let (pointer_node, keyboard_node) = {
        let mut state = inject.lock();
        (event_node(&mut state.pointer), event_node(&mut state.keyboard))
    };
    println!("pointer={}", pointer_node.display());
    println!("keyboard={}", keyboard_node.display());
    // Give the parent's readers time to open the devices before anything goes down.
    std::thread::sleep(Duration::from_millis(2500));
    inject.key(hid::KEY_A, true);
    inject.button(Button::Left, true);
    println!("holding");
    std::thread::sleep(Duration::from_secs(120));
}

#[test]
fn a_killed_seam_releases_the_keys_it_held() {
    if !enabled() {
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "linux::uinput::tests::helper_hold_a_key_until_killed", "--nocapture"])
        .env("SEAM_UINPUT_TEST", "1")
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the helper process");
    let libinput = Libinput::start();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok);
    let mut named = |prefix: &str| {
        lines
            .by_ref()
            .find_map(|line| line.split_once(prefix).map(|(_, path)| PathBuf::from(path.trim())))
            .expect("the helper names its devices")
    };
    let pointer_node = named("pointer=");
    let keyboard_node = named("keyboard=");
    let mut keyboard = open_reader(&keyboard_node);
    if let Some(libinput) = &libinput {
        assert!(libinput.saw(&keyboard_node, &["DEVICE_ADDED"]) && libinput.saw(&pointer_node, &["DEVICE_ADDED"]));
    }
    assert!(lines.by_ref().any(|line| line.contains("holding")), "the helper never pressed the key");
    assert_eq!(read(&mut keyboard, 1), vec![(EV_KEY, KEY_A, 1)]);
    if let Some(libinput) = &libinput {
        assert!(libinput.saw(&keyboard_node, &["KEY_A (30) pressed"]));
        assert!(libinput.saw(&pointer_node, &["BTN_LEFT", "pressed"]));
    }

    // SIGKILL: no destructor, no handler, nothing of Seam runs after this.
    child.kill().unwrap();
    child.wait().unwrap();

    // The kernel removes both devices because the process that made them is gone, and the input
    // library tells the compositor that the key and the button are up.
    assert!(wait_removed(&keyboard_node) && wait_removed(&pointer_node), "the devices outlived Seam");
    if let Some(libinput) = &libinput {
        assert!(libinput.saw(&keyboard_node, &["KEY_A (30) released"]), "the key stayed down after the kill");
        assert!(libinput.saw(&pointer_node, &["BTN_LEFT", "released"]), "the button stayed down after the kill");
    }
}
