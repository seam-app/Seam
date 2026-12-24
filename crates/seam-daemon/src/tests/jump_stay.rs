//! Jump keys and "Stay here" on real engines: three computers on loopback with mock keyboards,
//! mice and displays. The decisions themselves are tested in `seam_core` (`jump_stay_tests`);
//! here it is the wiring: the key that is swallowed, the grant that lands, the pin that every
//! computer shows and that ends when it must, and what a computer of 0.8.5 makes of it all.
//!
//! Simulated: no real keyboard, cursor or network is touched.

use std::collections::BTreeSet;

use super::*;
use crate::mock::MockHandle;
use seam_platform::InputBlock;

mod focus_cue;

const WAIT: Duration = Duration::from_secs(5);
const CTRL: u16 = hid::KEY_LEFT_CONTROL;
const ALT: u16 = hid::KEY_LEFT_ALT;
const SHIFT: u16 = hid::KEY_LEFT_SHIFT;
const MASK: u16 = hid::KEY_F24;

/// Computers 0, 1 and 2 stand left to right: Windows, a Mac, Windows.
pub(super) struct Trio {
    pub(super) engine: Vec<Engine>,
    pub(super) mock: Vec<MockHandle>,
    pub(super) id: Vec<Uuid>,
    pub(super) dir: Vec<PathBuf>,
    /// Keys of each computer's own keyboard that Seam let through to its own system.
    typed: Vec<Vec<(u16, bool)>>,
}

impl Trio {
    pub(super) fn new(combine: bool) -> Self {
        Self::with_old(combine, [false; 3])
    }

    /// `old[i]` makes computer `i` know nothing of jump keys and the pin, as 0.8.5 did.
    pub(super) fn with_old(combine: bool, old: [bool; 3]) -> Self {
        let os = [Os::Windows, Os::MacOs, Os::Windows];
        let mut trio = Self { engine: Vec::new(), mock: Vec::new(), id: Vec::new(), dir: Vec::new(), typed: vec![Vec::new(); 3] };
        for i in 0..3 {
            let id = Uuid::from_u128(4100 + i as u128);
            let dir = temp_config_dir(&format!("jump-{i}"));
            let (mock, backend) = MockPlatform::with_os_and_downloads(
                os[i], vec![display(i as u32 + 1, 800, 600)], Some(dir.join("downloads")),
            );
            mock.set_cursor_pos(i as u32 + 1, 200.0 + 10.0 * i as f64, 150.0);
            let opts = EngineStartOptions {
                peer_timeout: Duration::from_secs(4),
                permission_poll_interval: Duration::from_millis(80),
                jump_stay: !old[i],
                ..loopback_start_opts(id, &format!("computer {}", i + 1))
            };
            trio.engine.push(Engine::start_with_backend(dir.clone(), backend, opts).unwrap());
            trio.mock.push(mock);
            trio.id.push(id);
            trio.dir.push(dir);
        }
        let code = trio.engine[0].create_space("Jump", None).unwrap();
        let addr = trio.engine[0].listen_addr().unwrap();
        for i in 1..3 {
            trio.engine[i].join_space_at(&code, None, &[addr]).unwrap();
            assert!(wait_until(WAIT, || trio.engine[i].snapshot().active_host == trio.id[0]));
        }
        // Without discovery the two that joined have to be told of each other.
        let second = trio.engine[1].listen_addr().unwrap();
        trio.engine[2].connect_manual(&second.to_string()).unwrap();
        assert!(
            wait_until(WAIT, || trio.engine.iter().all(|e| e.snapshot().peers.iter().filter(|p| p.online && p.id != e.snapshot().local.id).count() == 2)),
            "all three computers see each other"
        );
        // A layout that another computer has just changed (a joiner adding its displays) is
        // refused, so read it again and try once more.
        let placed = wait_until(WAIT, || {
            let mut layout = trio.engine[0].snapshot().layout;
            for p in &mut layout.placements {
                let at = trio.id.iter().position(|id| *id == p.host).unwrap();
                p.gx = 800 * at as i32;
                p.gy = 0;
            }
            trio.engine[0].set_layout(layout).is_ok()
        });
        assert!(placed, "the layout is set");
        assert!(wait_until(WAIT, || trio.engine.iter().all(|e| e.snapshot().layout == trio.engine[0].snapshot().layout)));
        if !combine {
            let mut opts = trio.engine[0].snapshot().options;
            opts.combine_devices = false;
            trio.engine[0].set_options(opts);
            assert!(wait_until(WAIT, || trio.engine.iter().all(|e| !e.snapshot().options.combine_devices)));
        }
        assert!(wait_until(WAIT, || trio.mock[1].is_grabbed() && trio.mock[2].is_grabbed()));
        assert_eq!(trio.engine[0].snapshot().jump_order, trio.id);
        trio
    }

    /// A key of computer `i`'s own keyboard. Returns whether Seam swallowed it.
    pub(super) fn key(&mut self, i: usize, usage: u16, down: bool) -> bool {
        let swallowed = self.mock[i].emit(CapturedEvent::Key { usage, down });
        if !swallowed {
            self.typed[i].push((usage, down));
        }
        swallowed
    }

    /// Ctrl+Alt+Shift+`key` on computer `i`'s keyboard, pressed and released like a hand does.
    pub(super) fn hotkey(&mut self, i: usize, key: u16) {
        for modifier in [CTRL, ALT, SHIFT] {
            self.key(i, modifier, true);
        }
        assert!(self.key(i, key, true), "Seam swallows a hotkey's key");
        assert!(self.key(i, key, false));
        for modifier in [SHIFT, ALT, CTRL] {
            self.key(i, modifier, false);
        }
    }

    fn active(&self) -> Vec<Uuid> {
        self.engine.iter().map(|e| e.snapshot().active_host).collect()
    }

    pub(super) fn wait_active(&self, host: usize) {
        assert!(
            wait_until(WAIT, || self.active().iter().all(|a| *a == self.id[host])
                && (0..3).all(|i| self.mock[i].is_grabbed() == (i != host))),
            "cursor on computer {host}: active {:?}, grabbed {:?}",
            self.active(),
            self.mock.iter().map(MockHandle::is_grabbed).collect::<Vec<_>>()
        );
    }

    /// As [`Self::wait_active`] while a computer sleeps: that one holds no grab.
    fn wait_cursor(&self, host: usize) {
        assert!(
            wait_until(WAIT, || self.active().iter().all(|a| *a == self.id[host]) && !self.mock[host].is_grabbed()),
            "cursor on computer {host}: active {:?}",
            self.active()
        );
    }

    fn stay(&self) -> Vec<Option<Uuid>> {
        self.engine.iter().map(|e| e.snapshot().stay.map(|s| s.host)).collect()
    }

    fn wait_stay(&self, host: Option<usize>, among: &[usize]) {
        let want = host.map(|h| self.id[h]);
        assert!(
            wait_until(WAIT, || among.iter().all(|i| self.stay()[*i] == want)),
            "pin {want:?} shown on {among:?}: {:?}",
            self.stay()
        );
    }

    /// Every key event computer `i`'s system received: typed on its own keyboard or injected.
    fn keys(&self, i: usize) -> Vec<(u16, bool)> {
        let mut keys = self.typed[i].clone();
        keys.extend(self.mock[i].injected().into_iter().filter_map(|e| match e {
            InjectedEvent::Key { usage, down } => Some((usage, down)),
            _ => None,
        }));
        keys
    }

    /// Nothing is left down on any computer, and none of them ever saw `hotkey_keys`.
    pub(super) fn assert_clean(&self, hotkey_keys: &[u16]) {
        // Key releases travel behind the focus change.
        std::thread::sleep(Duration::from_millis(150));
        for i in 0..3 {
            let mut typed = BTreeSet::new();
            for (usage, down) in &self.typed[i] {
                if *down { typed.insert(*usage); } else { typed.remove(usage); }
            }
            let mut injected = BTreeSet::new();
            for event in self.mock[i].injected() {
                match event {
                    InjectedEvent::Key { usage, down: true } => { injected.insert(usage); }
                    InjectedEvent::Key { usage, down: false } => { injected.remove(&usage); typed.remove(&usage); }
                    _ => {}
                }
            }
            assert!(typed.is_empty() && injected.is_empty(), "computer {i} has keys down: typed {typed:?}, injected {injected:?}; all {:?}", self.keys(i));
            for key in hotkey_keys {
                assert!(!self.keys(i).iter().any(|(usage, _)| usage == key), "computer {i} saw hotkey key {key:#x}");
            }
        }
    }

    /// Computer `i`'s mouse pushes against its right edge. Returns whether Seam took the event.
    fn push_right(&self, i: usize) -> bool {
        self.mock[i].emit(CapturedEvent::Move { x: 799.0, y: 300.0, dx: 12.0, dy: 0.0 })
    }

    pub(super) fn cue(events: &mut tokio::sync::broadcast::Receiver<EngineEvent>) -> Option<(String, Option<Uuid>)> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match events.try_recv() {
                Ok(EngineEvent::Cue { code, host }) => return Some((code, host)),
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        None
    }
}

impl Drop for Trio {
    fn drop(&mut self) {
        for engine in &self.engine {
            engine.shutdown();
        }
        for dir in &self.dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[test]
fn jump_keys_carry_the_cursor_and_the_keyboard_between_three_computers() {
    for combine in [true, false] {
        let mut t = Trio::new(combine);
        let home = t.mock[0].cursor_pos();
        let on_third = t.mock[2].cursor_pos();

        // From the computer with the cursor to the third one.
        t.hotkey(0, hid::KEY_3);
        t.wait_active(2);
        assert_eq!(t.mock[2].cursor_pos(), on_third, "it lands where that cursor last was");
        assert!(t.key(0, hid::KEY_A, true) && t.key(0, hid::KEY_A, false));
        assert!(t.mock[2].wait_for_injected(WAIT, |e| e.contains(&InjectedEvent::Key { usage: hid::KEY_A, down: false })));
        assert!(!t.mock[1].injected().iter().any(|e| matches!(e, InjectedEvent::Key { .. })), "computer 2 was only passed by");

        // On to the second one while the cursor is on the third, then home.
        t.hotkey(0, hid::KEY_2);
        t.wait_active(1);
        t.hotkey(0, hid::KEY_1);
        t.wait_active(0);
        assert_eq!(t.mock[0].cursor_pos(), home, "the cursor is back where it was at home");
        t.assert_clean(&[hid::KEY_1, hid::KEY_2, hid::KEY_3]);

        // The mask key went only to Windows computers that held the hotkey's modifiers.
        assert!(!t.keys(1).iter().any(|(usage, _)| *usage == MASK), "a Mac needs no mask key");
        assert!(t.keys(0).contains(&(MASK, true)) && t.keys(2).contains(&(MASK, true)));

        // Next, previous and back.
        t.hotkey(0, hid::KEY_RIGHT_BRACKET);
        t.wait_active(1);
        t.hotkey(0, hid::KEY_LEFT_BRACKET);
        t.wait_active(0);
        t.hotkey(0, hid::KEY_GRAVE);
        t.wait_active(1);
        t.assert_clean(&[hid::KEY_RIGHT_BRACKET, hid::KEY_LEFT_BRACKET, hid::KEY_GRAVE]);
    }
}

#[test]
fn a_jump_from_another_keyboard_makes_that_computer_the_driver() {
    for combine in [true, false] {
        let mut t = Trio::new(combine);
        // Computer 3's keyboard, while the cursor is on computer 1.
        t.hotkey(2, hid::KEY_2);
        t.wait_active(1);
        assert!(t.key(2, hid::KEY_B, true) && t.key(2, hid::KEY_B, false));
        assert!(t.mock[1].wait_for_injected(WAIT, |e| e.contains(&InjectedEvent::Key { usage: hid::KEY_B, down: false })));
        // Pressed twice quickly, and for the computer the cursor is already on: nothing moves.
        let before = t.mock[1].cursor_pos();
        t.hotkey(2, hid::KEY_2);
        t.hotkey(2, hid::KEY_2);
        std::thread::sleep(Duration::from_millis(150));
        t.wait_active(1);
        assert_eq!(t.mock[1].cursor_pos(), before);
        t.assert_clean(&[hid::KEY_2]);
    }
}

#[test]
fn a_jump_comes_back_to_the_place_the_cursor_left_on_that_computer() {
    let mut t = Trio::new(true);
    t.hotkey(0, hid::KEY_2);
    t.wait_active(1);
    // Computer 1's mouse moves the cursor on computer 2.
    for _ in 0..10 {
        t.mock[0].emit(CapturedEvent::Move { x: 400.0, y: 300.0, dx: 17.0, dy: 9.0 });
    }
    let start = t.mock[1].cursor_pos();
    assert!(wait_until(WAIT, || t.mock[1].cursor_pos() != start || t.mock[1].cursor_pos().1 > 300.0));
    std::thread::sleep(Duration::from_millis(100));
    let left_at = t.mock[1].cursor_pos();
    t.hotkey(0, hid::KEY_3);
    t.wait_active(2);
    t.hotkey(0, hid::KEY_2);
    t.wait_active(1);
    assert_eq!(t.mock[1].cursor_pos(), left_at);
}

#[test]
fn a_jump_to_a_computer_that_cannot_take_the_cursor_is_refused_with_a_cue_and_not_queued() {
    let mut t = Trio::new(true);
    let mut events = t.engine[0].subscribe();

    // Computer 2 sleeps.
    t.mock[1].block_input(InputBlock::Display, true);
    t.mock[1].block_input(InputBlock::System, true);
    assert!(wait_until(WAIT, || t.engine[0].snapshot().peers.iter().any(|p| p.id == t.id[1]
        && p.input_status != seam_proto::InputAvailability::Available)));
    t.hotkey(0, hid::KEY_2);
    assert_eq!(Trio::cue(&mut events), Some(("jump:unavailable".into(), Some(t.id[1]))));
    t.wait_cursor(0);
    assert!(!t.mock[0].is_grabbed(), "the keyboard stays where it was");
    // Next skips it.
    t.hotkey(0, hid::KEY_RIGHT_BRACKET);
    t.wait_cursor(2);
    t.hotkey(0, hid::KEY_1);
    t.wait_cursor(0);

    // It wakes (and keeps its own devices, as after every wake): the refused jump was not
    // kept for later.
    t.mock[1].block_input(InputBlock::System, false);
    t.mock[1].block_input(InputBlock::Display, false);
    assert!(wait_until(WAIT, || t.engine[0].snapshot().peers.iter().any(|p| p.id == t.id[1]
        && p.input_status == seam_proto::InputAvailability::Available)));
    std::thread::sleep(Duration::from_millis(300));
    t.wait_cursor(0);

    // A computer with no such number, a drag, and a computer that is gone.
    t.hotkey(0, hid::KEY_7);
    assert_eq!(Trio::cue(&mut events), Some(("jump:noComputer".into(), None)));
    assert!(!t.mock[0].emit(CapturedEvent::Button { button: Button::Left, down: true }));
    t.hotkey(0, hid::KEY_2);
    assert_eq!(Trio::cue(&mut events), Some(("jump:drag".into(), None)));
    t.wait_cursor(0);
    t.mock[0].emit(CapturedEvent::Button { button: Button::Left, down: false });
    t.engine[2].shutdown();
    assert!(wait_until(WAIT, || t.engine[0].snapshot().peers.iter().any(|p| p.id == t.id[2] && !p.online)));
    t.hotkey(0, hid::KEY_3);
    assert_eq!(Trio::cue(&mut events), Some(("jump:unavailable".into(), Some(t.id[2]))));
    t.assert_clean(&[hid::KEY_2, hid::KEY_3, hid::KEY_7]);
}

#[test]
fn stay_here_turns_the_edges_off_and_every_computer_shows_it() {
    for combine in [true, false] {
        let mut t = Trio::new(combine);
        // Pinned from the tray of the computer the cursor is on.
        t.engine[0].set_stay(true).unwrap();
        t.wait_stay(Some(0), &[0, 1, 2]);
        for _ in 0..5 {
            assert!(!t.push_right(0), "the edge is a wall");
        }
        t.wait_active(0);
        // Typing and clicking stay with it.
        assert!(!t.key(0, hid::KEY_A, true) && !t.key(0, hid::KEY_A, false));

        // A jump still works, and ends the pin everywhere.
        t.hotkey(0, hid::KEY_2);
        t.wait_active(1);
        t.wait_stay(None, &[0, 1, 2]);

        // The hotkey pins the computer the cursor is on now: computer 2, driven from 1.
        t.hotkey(0, hid::KEY_0);
        t.wait_stay(Some(1), &[0, 1, 2]);
        t.mock[1].set_cursor_pos(2, 790.0, 300.0);
        for _ in 0..8 {
            t.mock[0].emit(CapturedEvent::Move { x: 400.0, y: 300.0, dx: 40.0, dy: 0.0 });
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(200));
        t.wait_active(1);
        assert_eq!(t.mock[1].cursor_pos().1, 799.0, "the cursor stops at the pinned computer's edge");

        // The same hotkey lets it go, and the same push crosses.
        t.hotkey(0, hid::KEY_0);
        t.wait_stay(None, &[0, 1, 2]);
        assert!(wait_until(WAIT, || {
            t.mock[0].emit(CapturedEvent::Move { x: 400.0, y: 300.0, dx: 40.0, dy: 0.0 });
            t.active().iter().all(|a| *a == t.id[2])
        }));
        t.assert_clean(&[hid::KEY_0, hid::KEY_2]);
    }
}

/// The pin was announced once, when it was made. A computer that repaired its focus after that
/// (a link was gone for a moment) took the cursor's place back from the next `Focus`, but showed
/// no pin any more, for as long as the pin lasted.
#[test]
fn a_computer_that_lost_sight_of_the_pin_shows_it_again() {
    let t = Trio::new(true);
    t.engine[0].set_stay(true).unwrap();
    t.wait_stay(Some(0), &[0, 1, 2]);
    t.engine[1].test_forget_stay(t.id[0]);
    t.wait_stay(None, &[1]);
    // With every tenth report at the latest, one a second.
    assert!(wait_until(Duration::from_secs(15), || {
        t.engine[1].snapshot().stay.map(|stay| stay.host) == Some(t.id[0])
    }));
}

#[test]
fn the_emergency_release_ends_the_pin_and_brings_everything_home() {
    let mut t = Trio::new(true);
    t.hotkey(0, hid::KEY_2);
    t.wait_active(1);
    t.hotkey(0, hid::KEY_0);
    t.wait_stay(Some(1), &[0, 1, 2]);
    for modifier in [CTRL, ALT, SHIFT] {
        t.key(0, modifier, true);
    }
    t.key(0, hid::KEY_ESCAPE, true);
    assert!(wait_until(WAIT, || !t.mock[0].is_grabbed()), "the emergency release frees this computer");
    t.wait_stay(None, &[0, 1, 2]);
    t.key(0, hid::KEY_ESCAPE, false);
    for modifier in [SHIFT, ALT, CTRL] {
        t.key(0, modifier, false);
    }
    // And on the pinned computer itself.
    let t = Trio::new(true);
    t.engine[0].set_stay(true).unwrap();
    t.wait_stay(Some(0), &[0, 1, 2]);
    t.mock[0].emit(CapturedEvent::EmergencyRelease);
    t.wait_stay(None, &[0, 1, 2]);
}

#[test]
fn the_pin_ends_when_the_pinned_computer_sleeps_disconnects_or_seam_restarts() {
    // Sleep while the cursor is there.
    let mut t = Trio::new(true);
    t.hotkey(0, hid::KEY_2);
    t.wait_active(1);
    t.hotkey(0, hid::KEY_0);
    t.wait_stay(Some(1), &[0, 1, 2]);
    t.mock[1].block_input(InputBlock::Display, true);
    t.mock[1].block_input(InputBlock::System, true);
    assert!(wait_until(WAIT, || t.engine[0].snapshot().active_host != t.id[1] && !t.mock[0].is_grabbed()),
        "the cursor comes back to the computer that drove it");
    t.wait_stay(None, &[0, 1, 2]);
    t.mock[1].block_input(InputBlock::System, false);
    t.mock[1].block_input(InputBlock::Display, false);
    assert!(wait_until(WAIT, || t.engine[0].snapshot().peers.iter().any(|p| p.id == t.id[1]
        && p.input_status == seam_proto::InputAvailability::Available)));
    // Awake again it is not pinned: the cursor crosses onto it and off it.
    t.wait_stay(None, &[0, 1, 2]);
    assert!(wait_until(WAIT, || { t.push_right(0); t.active()[0] == t.id[1] }));
    t.wait_stay(None, &[0, 1, 2]);

    // It disconnects while the cursor is there.
    let mut t = Trio::new(true);
    t.hotkey(0, hid::KEY_2);
    t.wait_active(1);
    t.hotkey(0, hid::KEY_0);
    t.wait_stay(Some(1), &[0, 1, 2]);
    t.engine[1].shutdown();
    assert!(wait_until(WAIT, || t.engine[0].snapshot().active_host == t.id[0] && !t.mock[0].is_grabbed()));
    t.wait_stay(None, &[0, 2]);

    // Seam restarts on the pinned computer: nothing of the pin is kept.
    let dir = temp_config_dir("jump-restart");
    let id = Uuid::from_u128(4190);
    let start = || {
        let (mock, backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 800, 600)]);
        (mock, Engine::start_with_backend(dir.clone(), backend, loopback_start_opts(id, "alone")).unwrap())
    };
    let (_mock, engine) = start();
    engine.create_space("Restart", None).unwrap();
    engine.set_stay(true).unwrap();
    assert!(wait_until(WAIT, || engine.snapshot().stay.is_some()));
    engine.shutdown();
    let (_mock, engine) = start();
    assert_eq!(engine.snapshot().stay, None);
    // Leaving the Space ends it too.
    engine.set_stay(true).unwrap();
    engine.leave_space();
    assert_eq!(engine.snapshot().stay, None);
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

/// Frozen behaviour: computer 2 knows nothing of jump keys and the pin, as 0.8.5.
#[test]
fn with_a_computer_of_0_8_5_a_jump_works_and_a_pin_there_is_refused_cleanly() {
    for combine in [true, false] {
        let mut t = Trio::with_old(combine, [false, true, false]);
        let mut events = t.engine[0].subscribe();

        // A jump to it is the grant it has always understood. It lands in the middle of its
        // main display, because it does not know better.
        t.hotkey(0, hid::KEY_2);
        t.wait_active(1);
        assert_eq!(t.mock[1].cursor_pos(), (2, 400.0, 300.0));
        assert!(t.key(0, hid::KEY_A, true) && t.key(0, hid::KEY_A, false));
        assert!(t.mock[1].wait_for_injected(WAIT, |e| e.contains(&InjectedEvent::Key { usage: hid::KEY_A, down: false })));

        // It cannot be pinned: the new computer says so and changes nothing.
        t.hotkey(0, hid::KEY_0);
        assert_eq!(Trio::cue(&mut events), Some(("stay:old".into(), Some(t.id[1]))));
        assert_eq!(t.engine[0].set_stay(true), Err("stay:old".into()));
        assert_eq!(t.stay(), [None, None, None]);
        // Its edges work as before.
        t.mock[1].set_cursor_pos(2, 790.0, 300.0);
        assert!(wait_until(WAIT, || {
            t.mock[0].emit(CapturedEvent::Move { x: 400.0, y: 300.0, dx: 40.0, dy: 0.0 });
            t.active().iter().all(|a| *a == t.id[2])
        }));

        // A jump away from it and past it, and a pin on a new computer that it watches.
        t.hotkey(0, hid::KEY_1);
        t.wait_active(0);
        t.engine[0].set_stay(true).unwrap();
        t.wait_stay(Some(0), &[0, 2]);
        assert_eq!(t.stay()[1], None, "the old computer shows nothing");
        assert!(!t.push_right(0));
        t.wait_active(0);
        t.engine[0].set_stay(false).unwrap();
        t.wait_stay(None, &[0, 2]);
        t.assert_clean(&[hid::KEY_0, hid::KEY_1, hid::KEY_2]);

        // Its own keyboard has no hotkeys: the keys go where its keys go, as in 0.8.5.
        for modifier in [CTRL, ALT, SHIFT] {
            t.key(1, modifier, true);
        }
        t.key(1, hid::KEY_3, true);
        t.key(1, hid::KEY_3, false);
        for modifier in [SHIFT, ALT, CTRL] {
            t.key(1, modifier, false);
        }
        std::thread::sleep(Duration::from_millis(200));
        assert!(t.active().iter().all(|a| *a != t.id[2]), "no jump from an old keyboard");
    }
}

/// Frozen behaviour the other way round: an old computer drives a new one that is pinned.
#[test]
fn a_pinned_new_computer_holds_the_cursor_against_an_old_computers_mouse() {
    let mut t = Trio::with_old(true, [true, false, false]);
    // The old computer 1 crosses onto 2 with its mouse, as it always could.
    assert!(wait_until(WAIT, || { t.push_right(0); t.active().iter().all(|a| *a == t.id[1]) }));
    t.engine[1].set_stay(true).unwrap();
    t.wait_stay(Some(1), &[1, 2]);
    t.mock[1].set_cursor_pos(2, 790.0, 300.0);
    for _ in 0..8 {
        t.mock[0].emit(CapturedEvent::Move { x: 400.0, y: 300.0, dx: 40.0, dy: 0.0 });
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(200));
    t.wait_active(1);
    // The old computer's emergency release still frees it, and that ends the pin.
    for modifier in [CTRL, ALT, SHIFT] {
        t.key(0, modifier, true);
    }
    t.key(0, hid::KEY_ESCAPE, true);
    assert!(wait_until(WAIT, || !t.mock[0].is_grabbed()));
    t.wait_stay(None, &[1, 2]);
}

#[test]
fn hotkeys_are_changed_checked_saved_and_paused_while_settings_record() {
    let dir = temp_config_dir("jump-settings");
    let id = Uuid::from_u128(4195);
    let start = || {
        let (mock, backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 800, 600)]);
        (mock, Engine::start_with_backend(dir.clone(), backend, loopback_start_opts(id, "alone")).unwrap())
    };
    let (_mock, engine) = start();
    let text = |engine: &Engine| serde_json::to_value(&engine.snapshot().options.hotkeys).unwrap();
    assert_eq!(text(&engine)["jump"][0], "Ctrl+Alt+Shift+Digit1");
    assert_eq!(text(&engine)["stay"], "Ctrl+Alt+Shift+Digit0");

    engine.set_hotkey("jump1", Some("Ctrl+Alt+F1")).unwrap();
    assert_eq!(engine.set_hotkey("next", Some("Ctrl+Alt+F1")), Err("hotkey:inUse:jump1".into()));
    assert_eq!(engine.set_hotkey("next", Some("KeyA")), Err("hotkey:needsModifier".into()));
    assert_eq!(engine.set_hotkey("next", Some("Ctrl+Alt+Shift+Escape")), Err("hotkey:reserved".into()));
    assert_eq!(engine.set_hotkey("fly", Some("Ctrl+Alt+F2")), Err("hotkey:unknown".into()));
    engine.set_hotkey("back", None).unwrap();
    assert_eq!(text(&engine)["jump"][0], "Ctrl+Alt+F1");
    assert_eq!(text(&engine)["back"], serde_json::Value::Null);

    // Other options do not undo them, and they are there after a restart.
    let mut opts = engine.snapshot().options;
    opts.hotkeys = seam_core::hotkeys::Hotkeys::default();
    opts.clipboard_sync = !opts.clipboard_sync;
    engine.set_options(opts);
    assert_eq!(text(&engine)["jump"][0], "Ctrl+Alt+F1");
    engine.shutdown();
    let (mock, engine) = start();
    assert_eq!(text(&engine)["jump"][0], "Ctrl+Alt+F1");
    assert_eq!(text(&engine)["back"], serde_json::Value::Null);

    // While Settings waits for a combination the keys reach the page.
    engine.record_hotkeys(true);
    for modifier in [CTRL, ALT] {
        mock.emit(CapturedEvent::Key { usage: modifier, down: true });
    }
    assert!(!mock.emit(CapturedEvent::Key { usage: hid::KEY_F1, down: true }));
    mock.emit(CapturedEvent::Key { usage: hid::KEY_F1, down: false });
    engine.record_hotkeys(false);
    assert!(mock.emit(CapturedEvent::Key { usage: hid::KEY_F1, down: true }), "and are hotkeys again afterwards");

    engine.reset_hotkey(Some("jump1")).unwrap();
    assert_eq!(text(&engine)["jump"][0], "Ctrl+Alt+Shift+Digit1");
    engine.reset_hotkey(None).unwrap();
    assert_eq!(text(&engine)["back"], "Ctrl+Alt+Shift+Backquote");
    engine.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_computer_takes_the_cursor_again_after_its_own_emergency_release() {
    for combine in [true, false] {
        let mut t = Trio::new(combine);
        t.mock[1].emit(CapturedEvent::EmergencyRelease);
        t.wait_cursor(1);
        t.mock[0].emit(CapturedEvent::EmergencyRelease);
        t.wait_cursor(0);
        assert!(!t.mock[1].is_grabbed(), "its own keyboard and mouse stay with it");

        // The jump, and the way back.
        t.hotkey(0, hid::KEY_2);
        t.wait_cursor(1);
        assert!(t.mock[0].is_grabbed());
        t.hotkey(0, hid::KEY_1);
        t.wait_cursor(0);
        // The border.
        let _ = t.push_right(0);
        t.wait_cursor(1);
        assert!(!t.mock[1].is_grabbed());
    }
}

#[test]
fn jump_back_lands_at_cursor_moved_by_focus_take_replay() {
    let mut t = Trio::new(false);
    t.wait_active(0);
    assert!(t.mock[2].is_grabbed());
    let (_, start_x, start_y) = t.mock[2].cursor_pos();

    // Moving grabbed computer 2's mouse with combine_devices=false triggers FocusTake ->
    // FocusGrant -> ReplayLocal(MoveRel), shifting computer 2's cursor without a subsequent
    // local capture Move event.
    t.mock[2].emit(CapturedEvent::Move {
        x: start_x,
        y: start_y,
        dx: -200.0,
        dy: -40.0,
    });
    t.wait_active(2);
    assert!(
        wait_until(WAIT, || {
            let (_, x, y) = t.mock[2].cursor_pos();
            (x - (start_x - 200.0)).abs() <= 2.0 && (y - (start_y - 40.0)).abs() <= 2.0
        }),
        "replayed move must move computer 2's cursor, got {:?}",
        t.mock[2].cursor_pos()
    );
    let (_, moved_x, moved_y) = t.mock[2].cursor_pos();

    // Jump from computer 1 to computer 1, then Back to computer 2: must land at (moved_x, moved_y),
    // NOT at the stale pre-replay position (start_x, start_y)!
    t.hotkey(1, hid::KEY_2);
    t.wait_active(1);
    t.hotkey(1, hid::KEY_GRAVE);
    t.wait_active(2);
    let (_, back_x, back_y) = t.mock[2].cursor_pos();
    assert!(
        (back_x - moved_x).abs() <= 2.0 && (back_y - moved_y).abs() <= 2.0,
        "Jump Back landed at ({back_x:.1}, {back_y:.1}), expected ({moved_x:.1}, {moved_y:.1}) (stale start was ({start_x:.1}, {start_y:.1}))"
    );
}
