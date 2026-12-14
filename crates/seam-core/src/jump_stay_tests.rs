//! Jump keys and "stay here": the decisions, on plain `FocusSession`s with simulated time.
//! Nothing here touches a real keyboard, cursor or network.

use std::collections::VecDeque;

use seam_proto::Placement;
use uuid::Uuid;

use super::*;
use crate::hotkeys::{jump_choice, jump_order, JumpChoice};

const CTRL: u16 = hid::KEY_LEFT_CONTROL;
const ALT: u16 = hid::KEY_LEFT_ALT;
const SHIFT: u16 = hid::KEY_LEFT_SHIFT;

fn h(n: u128) -> HostId {
    Uuid::from_u128(n)
}

fn layout3() -> Layout {
    let place = |n: u128, gx| Placement { host: h(n), display_id: n as u32, gx, gy: 0, w: 800, h: 600 };
    Layout::new(1, h(1), vec![place(1, 0), place(2, 800), place(3, 1600)])
}

fn centre(n: u128) -> Target {
    Target { host: h(n), display_id: n as u32, x: 400.0, y: 300.0 }
}

/// What a computer did to itself, in order.
#[derive(Debug, Clone, PartialEq)]
enum Did {
    Grab(bool),
    Warp(u32, f64, f64),
    /// A key event this computer's own system received (replayed locally).
    LocalKey(u16, bool),
    LocalButton(Button, bool),
    /// A key event injected here on behalf of another computer.
    Injected(HostId, u16, bool),
}

/// Three computers (1, 2, 3 from left to right) whose messages are delivered by hand, so a test
/// decides the order in which they arrive.
struct Mesh {
    s: Vec<FocusSession>,
    os: Vec<Os>,
    did: Vec<Vec<Did>>,
    /// Messages on their way: `(from, to, message)`.
    wire: VecDeque<(usize, usize, Message)>,
    now: u64,
}

impl Mesh {
    fn new(combine: bool) -> Self {
        Self::with_os(combine, [Os::Windows, Os::MacOs, Os::Windows])
    }

    fn with_os(combine: bool, os: [Os; 3]) -> Self {
        let mut s = Vec::new();
        for (i, os) in os.iter().enumerate() {
            let mut session = FocusSession::new(h(i as u128 + 1), *os);
            session.set_options(combine, ModifierLayout::Positional, 4.0);
            session.set_hotkeys(Hotkeys::default());
            if i == 0 {
                session.enter_space_as_creator();
            } else {
                session.enter_space_as_joiner();
            }
            // Every computer sees the Space's first focus: the cursor is on computer 1.
            session.on_focus_message(FocusState::new(h(1), 1), |_| true);
            s.push(session);
        }
        let mut mesh = Self { s, os: os.to_vec(), did: vec![Vec::new(); 3], wire: VecDeque::new(), now: 1_000 };
        mesh.settle();
        for did in &mut mesh.did {
            did.clear();
        }
        mesh
    }

    fn idx(host: HostId) -> usize {
        (host.as_u128() - 1) as usize
    }

    /// Take the actions computer `i` produced: local ones happen at once, messages go on the wire.
    fn act(&mut self, i: usize, actions: Vec<FocusAction>) {
        for action in actions {
            match action {
                FocusAction::SetGrab(on) => self.did[i].push(Did::Grab(on)),
                FocusAction::WarpLocal { display_id, x, y } => self.did[i].push(Did::Warp(display_id, x, y)),
                FocusAction::ReplayLocal(PendingLocalEvent::Key { usage, down }) => {
                    self.did[i].push(Did::LocalKey(usage, down))
                }
                FocusAction::ReplayLocal(PendingLocalEvent::Button { button, down }) => {
                    self.did[i].push(Did::LocalButton(button, down))
                }
                FocusAction::ReplayLocal(_) => {}
                FocusAction::SendTcp { to, message } => self.wire.push_back((i, Self::idx(to), message)),
                FocusAction::BroadcastTcp { except, message } => {
                    for to in 0..self.s.len() {
                        if to != i && except != Some(h(to as u128 + 1)) {
                            self.wire.push_back((i, to, message.clone()));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn receive(&mut self, from: usize, to: usize, message: Message) {
        let sender = h(from as u128 + 1);
        let actions = match message {
            Message::FocusGrant { driver, epoch, to: host, display_id, x, y } => {
                // What the engine does: a jump's entry point becomes the remembered place.
                let displays = [seam_proto::DisplayInfo {
                    id: to as u32 + 1,
                    name: String::new(),
                    local_x: 0,
                    local_y: 0,
                    width: 800,
                    height: 600,
                    scale: 1.0,
                    primary: true,
                }];
                let (mut display_id, mut x, mut y) = (display_id, f64::from(x), f64::from(y));
                if is_jump_entry(&displays, display_id, x, y) {
                    (display_id, x, y) = self.s[to].last_local_cursor();
                }
                self.s[to].on_focus_grant_at(FocusState { host, driver, epoch }, display_id, x, y, self.now)
            }
            Message::Focus { driver, host, epoch } => {
                self.s[to].on_focus_message(FocusState { host, driver, epoch }, |_| true)
            }
            Message::FocusTake { epoch, requester, display_id, x, y } => {
                self.s[to].on_focus_take(sender, epoch, requester, display_id, f64::from(x), f64::from(y), |_| true)
            }
            Message::Key { usage, down, .. } => {
                if self.s[to].is_focus() && self.s[to].accepts_remote_input(sender) {
                    self.did[to].push(Did::Injected(sender, usage, down));
                }
                Vec::new()
            }
            _ => Vec::new(),
        };
        self.act(to, actions);
    }

    /// Deliver everything that is on the wire, and what that causes.
    fn settle(&mut self) {
        while let Some((from, to, message)) = self.wire.pop_front() {
            self.receive(from, to, message);
        }
    }

    /// A key of computer `i`'s own keyboard. Returns whether Seam swallowed it.
    fn key(&mut self, i: usize, usage: u16, down: bool) -> bool {
        let os = self.os.clone();
        let (swallowed, actions) =
            self.s[i].on_local_key_at(usage, down, self.now, |host| os.get(Self::idx(host)).copied());
        if !swallowed {
            self.did[i].push(Did::LocalKey(usage, down));
        }
        self.act(i, actions);
        swallowed
    }

    /// Hold Ctrl+Alt+Shift on computer `i`, press `key`, and do what the engine does with the
    /// hotkey that fires. The modifiers stay down.
    fn hotkey(&mut self, i: usize, key: u16) -> Option<Result<(), JumpRefusal>> {
        for modifier in [CTRL, ALT, SHIFT] {
            if !self.s[i].held_modifiers.contains_key(&modifier) {
                self.key(i, modifier, true);
                self.settle();
            }
        }
        assert!(self.key(i, key, true), "a hotkey's key is swallowed");
        let action = self.s[i].take_fired_hotkey()?;
        let result = self.run(i, action);
        self.key(i, key, false);
        Some(result)
    }

    fn run(&mut self, i: usize, action: HotkeyAction) -> Result<(), JumpRefusal> {
        let order = jump_order(&layout3());
        let choice = jump_choice(action, &order, self.s[i].focus().host, self.s[i].back_host(), |_| true);
        let JumpChoice::To(host) = choice else {
            return Err(JumpRefusal::Unavailable);
        };
        let target = if host == h(i as u128 + 1) {
            let (display_id, x, y) = self.s[i].last_local_cursor();
            Target { host, display_id, x, y }
        } else {
            centre(host.as_u128())
        };
        let actions = self.s[i].jump_to(target, |_| true)?;
        self.act(i, actions);
        Ok(())
    }

    fn release_modifiers(&mut self, i: usize) {
        for modifier in [SHIFT, ALT, CTRL] {
            self.key(i, modifier, false);
        }
        self.settle();
    }

    fn focus(&self) -> Vec<FocusState> {
        self.s.iter().map(FocusSession::focus).collect()
    }

    fn agreed(&self) -> FocusState {
        let focus = self.focus();
        assert!(focus.iter().all(|f| *f == focus[0]), "computers disagree: {focus:?}");
        focus[0]
    }

    /// Keys that are down in each computer's own system, from what was typed or injected there.
    fn keys_down(&self, i: usize) -> BTreeSet<u16> {
        let mut down = BTreeSet::new();
        for did in &self.did[i] {
            match did {
                Did::LocalKey(usage, true) | Did::Injected(_, usage, true) => {
                    down.insert(*usage);
                }
                Did::LocalKey(usage, false) | Did::Injected(_, usage, false) => {
                    down.remove(usage);
                }
                _ => {}
            }
        }
        down
    }

    fn saw_key(&self, i: usize, key: u16) -> bool {
        self.did[i]
            .iter()
            .any(|did| matches!(did, Did::LocalKey(usage, _) | Did::Injected(_, usage, _) if *usage == key))
    }
}

#[test]
fn a_jump_takes_the_cursor_and_the_keyboard_to_the_computer_at_once() {
    for combine in [true, false] {
        let mut m = Mesh::new(combine);
        assert_eq!(m.hotkey(0, hid::KEY_3), Some(Ok(())));
        m.settle();
        assert_eq!(m.agreed().host, h(3));
        assert_eq!(m.agreed().driver, h(1));
        assert!(m.s[0].is_grabbed() && !m.s[2].is_grabbed());
        // It lands where the cursor last was on that computer: here its starting place.
        assert!(m.did[2].contains(&Did::Warp(1, 100.0, 100.0)), "{:?}", m.did[2]);
        m.release_modifiers(0);

        // The keyboard follows at once.
        m.key(0, hid::KEY_A, true);
        m.key(0, hid::KEY_A, false);
        m.settle();
        assert!(m.did[2].ends_with(&[Did::Injected(h(1), hid::KEY_A, true), Did::Injected(h(1), hid::KEY_A, false)]));
    }
}

#[test]
fn a_hotkey_is_typed_nowhere_and_leaves_no_key_down_anywhere() {
    for combine in [true, false] {
        // From the computer the cursor is on, to another one, on to a third, and home.
        let mut m = Mesh::new(combine);
        for key in [hid::KEY_2, hid::KEY_3, hid::KEY_1] {
            assert_eq!(m.hotkey(0, key), Some(Ok(())), "combine {combine}");
            m.settle();
            // The key repeats while it is held, and is released after the jump.
            assert!(m.key(0, key, true) || m.s[0].take_fired_hotkey().is_none());
            m.release_modifiers(0);
            for i in 0..3 {
                assert!(!m.saw_key(i, key), "computer {i} saw the hotkey's key, combine {combine}");
                assert_eq!(m.keys_down(i), BTreeSet::new(), "computer {i}, combine {combine}: {:?}", m.did[i]);
            }
        }
        assert_eq!(m.agreed().host, h(1));
    }
}

#[test]
fn the_hotkey_modifiers_stay_with_the_computer_they_were_pressed_for() {
    let mut m = Mesh::new(true);
    m.hotkey(0, hid::KEY_2).unwrap().unwrap();
    m.settle();
    m.release_modifiers(0);
    for did in &mut m.did {
        did.clear();
    }

    // Now the modifiers go down on computer 2, where the cursor is, and a jump leads to 3.
    m.hotkey(0, hid::KEY_3).unwrap().unwrap();
    m.settle();
    // Computer 2 got each modifier's press and its release, and nothing else.
    let on_two: Vec<_> = m.did[1].iter().filter(|d| matches!(d, Did::Injected(..))).cloned().collect();
    assert_eq!(on_two.len(), 6, "{on_two:?}");
    assert_eq!(m.keys_down(1), BTreeSet::new());
    // Computer 3 sees no modifier at all: not now, and not when the fingers lift.
    m.release_modifiers(0);
    assert!(!m.did[2].iter().any(|d| matches!(d, Did::Injected(..) | Did::LocalKey(..))), "{:?}", m.did[2]);
    // The next plain key is typed on computer 3 without any modifier.
    m.key(0, hid::KEY_A, true);
    m.settle();
    assert_eq!(m.keys_down(2), BTreeSet::from([hid::KEY_A]));
}

#[test]
fn the_hotkey_modifiers_are_masked_on_a_windows_computer_only() {
    // The keyboard's own computer runs Windows and has the cursor.
    let mut m = Mesh::new(true);
    m.hotkey(0, hid::KEY_2).unwrap().unwrap();
    let mask: Vec<_> = m.did[0].iter().filter(|d| matches!(d, Did::LocalKey(usage, _) if *usage == MASK_KEY)).collect();
    assert_eq!(mask, [&Did::LocalKey(MASK_KEY, true), &Did::LocalKey(MASK_KEY, false)]);
    m.settle();
    m.release_modifiers(0);

    // The modifiers are held on computer 2, a Mac: it gets no mask key.
    m.hotkey(0, hid::KEY_3).unwrap().unwrap();
    m.settle();
    m.release_modifiers(0);
    assert!(!m.saw_key(1, MASK_KEY));

    // They are held on computer 3, which runs Windows: it gets one, before their release.
    for did in &mut m.did {
        did.clear();
    }
    m.hotkey(0, hid::KEY_1).unwrap().unwrap();
    m.settle();
    let keys: Vec<_> = m.did[2].iter().filter_map(|d| match d {
        Did::Injected(_, usage, down) => Some((*usage, *down)),
        _ => None,
    }).collect();
    assert_eq!(&keys[3..5], [(MASK_KEY, true), (MASK_KEY, false)], "{keys:?}");
    assert_eq!(m.keys_down(2), BTreeSet::new());

    // A Mac's own keyboard, and the switch that turns the mask off.
    let mut mac = Mesh::with_os(true, [Os::MacOs, Os::Windows, Os::Windows]);
    mac.hotkey(0, hid::KEY_2).unwrap().unwrap();
    assert!(!mac.saw_key(0, MASK_KEY));
    let mut off = Mesh::new(true);
    off.s[0].set_hotkey_mask(false);
    off.hotkey(0, hid::KEY_2).unwrap().unwrap();
    assert!(!off.saw_key(0, MASK_KEY));
}

#[test]
fn only_the_exact_combination_fires_and_never_in_the_middle_of_typing() {
    let mut m = Mesh::new(true);
    // Fewer modifiers, or one more, is not the hotkey.
    m.key(0, CTRL, true);
    m.key(0, ALT, true);
    assert!(!m.key(0, hid::KEY_2, true));
    m.key(0, hid::KEY_2, false);
    m.key(0, SHIFT, true);
    m.key(0, hid::KEY_LEFT_GUI, true);
    assert!(!m.key(0, hid::KEY_2, true));
    m.key(0, hid::KEY_2, false);
    m.key(0, hid::KEY_LEFT_GUI, false);
    assert!(m.s[0].take_fired_hotkey().is_none());

    // A key that was down before the modifiers joined it is typing: its repeat is no hotkey.
    m.release_modifiers(0);
    assert!(!m.key(0, hid::KEY_2, true));
    for modifier in [CTRL, ALT, SHIFT] {
        m.key(0, modifier, true);
    }
    assert!(!m.key(0, hid::KEY_2, true));
    assert!(m.s[0].take_fired_hotkey().is_none());
    m.key(0, hid::KEY_2, false);

    // AltGr on Windows is how many layouts type a character: never a hotkey.
    m.release_modifiers(0);
    for modifier in [CTRL, hid::KEY_RIGHT_ALT, SHIFT] {
        m.key(0, modifier, true);
    }
    assert!(!m.key(0, hid::KEY_2, true));
    assert!(m.s[0].take_fired_hotkey().is_none());
    assert_eq!(m.agreed().host, h(1));
}

#[test]
fn a_modifier_whose_release_was_never_seen_does_not_turn_typing_into_a_hotkey() {
    let mut m = Mesh::new(true);
    // The releases happen on the lock screen: this computer never hears of them.
    for modifier in [CTRL, ALT, SHIFT] {
        m.key(0, modifier, true);
    }
    m.now += HOTKEY_MODIFIER_FRESH_MS + 1;
    assert!(!m.key(0, hid::KEY_2, true), "a plain 2 long afterwards is typed");
    assert!(m.s[0].take_fired_hotkey().is_none());

    // Sleep, a lost capture and waking forget them at once.
    let mut m = Mesh::new(true);
    for modifier in [CTRL, ALT, SHIFT] {
        m.key(0, modifier, true);
    }
    m.s[0].detach_input();
    m.s[0].resume_input();
    assert!(!m.key(0, hid::KEY_2, true));
    assert!(m.s[0].take_fired_hotkey().is_none());

    // Held for a row of hotkeys they stay good.
    let mut m = Mesh::new(true);
    for key in [hid::KEY_2, hid::KEY_3, hid::KEY_2] {
        m.now += HOTKEY_MODIFIER_FRESH_MS - 1;
        assert_eq!(m.hotkey(0, key), Some(Ok(())));
        m.settle();
    }
    assert_eq!(m.agreed().host, h(2));
}

#[test]
fn the_emergency_release_outranks_every_hotkey_and_the_pin() {
    let mut m = Mesh::new(true);
    m.hotkey(0, hid::KEY_2).unwrap().unwrap();
    m.settle();
    m.s[1].set_stay(true);
    // Ctrl+Alt+Shift are still down from the jump: Esc is the emergency release.
    assert!(m.key(0, hid::KEY_ESCAPE, true));
    assert!(m.s[0].take_fired_hotkey().is_none());
    m.settle();
    assert!(m.s[0].local_pointer() && !m.s[0].is_grabbed());
    assert_eq!(m.s[1].stay(), Stay::Off, "the cursor left computer 2: its pin is over");

    // It works while the settings page records a hotkey, and it ends a pin on this computer.
    let mut m = Mesh::new(true);
    m.s[0].pause_hotkeys(Some(m.now + 30_000));
    m.s[0].set_stay(true);
    for modifier in [CTRL, ALT, SHIFT] {
        m.key(0, modifier, true);
    }
    assert!(m.key(0, hid::KEY_ESCAPE, true));
    assert_eq!(m.s[0].stay(), Stay::Off);

    // No hotkey can be given the emergency combination.
    assert!("Ctrl+Alt+Shift+Escape".parse::<crate::hotkeys::Chord>().is_err());
}

#[test]
fn while_settings_record_a_combination_no_hotkey_fires() {
    let mut m = Mesh::new(true);
    m.s[0].pause_hotkeys(Some(m.now + 30_000));
    for modifier in [CTRL, ALT, SHIFT] {
        m.key(0, modifier, true);
    }
    assert!(!m.key(0, hid::KEY_2, true), "the settings page must see the key");
    assert!(m.s[0].take_fired_hotkey().is_none());
    m.key(0, hid::KEY_2, false);
    m.s[0].pause_hotkeys(None);
    assert!(m.key(0, hid::KEY_2, true));
    assert_eq!(m.s[0].take_fired_hotkey(), Some(HotkeyAction::Jump(1)));
    m.key(0, hid::KEY_2, false);

    // A page that never says "done" does not switch the hotkeys off for good.
    m.s[0].pause_hotkeys(Some(m.now + 30_000));
    m.now += 30_000;
    m.release_modifiers(0);
    for modifier in [CTRL, ALT, SHIFT] {
        m.key(0, modifier, true);
    }
    assert!(m.key(0, hid::KEY_2, true));
    assert_eq!(m.s[0].take_fired_hotkey(), Some(HotkeyAction::Jump(1)));
}

#[test]
fn a_jump_to_the_computer_the_cursor_is_on_does_nothing() {
    for combine in [true, false] {
        let mut m = Mesh::new(combine);
        let before = m.agreed();
        assert_eq!(m.hotkey(0, hid::KEY_1), Some(Ok(())));
        assert!(m.wire.is_empty() && !m.did[0].iter().any(|d| matches!(d, Did::Grab(_) | Did::Warp(..))));
        assert_eq!(m.agreed(), before);

        m.hotkey(0, hid::KEY_2).unwrap().unwrap();
        m.settle();
        let before = m.agreed();
        m.did[1].clear();
        // Pressed twice quickly: the second press changes nothing.
        assert_eq!(m.hotkey(0, hid::KEY_2), Some(Ok(())));
        m.settle();
        assert_eq!(m.agreed(), before);
        assert!(!m.did[1].iter().any(|d| matches!(d, Did::Warp(..))), "{:?}", m.did[1]);
    }
}

#[test]
fn a_jump_home_puts_the_cursor_back_where_it_was() {
    let mut m = Mesh::new(true);
    m.s[0].set_last_local_cursor(1, 640.0, 480.0);
    m.hotkey(0, hid::KEY_3).unwrap().unwrap();
    m.settle();
    m.did[0].clear();
    m.hotkey(0, hid::KEY_1).unwrap().unwrap();
    m.settle();
    assert_eq!(m.agreed().host, h(1));
    assert!(m.did[0].contains(&Did::Grab(false)) && m.did[0].contains(&Did::Warp(1, 640.0, 480.0)));
    assert!(m.s[0].local_pointer());
    assert!(m.s[1].is_grabbed() && m.s[2].is_grabbed());
}

#[test]
fn a_jump_comes_back_to_the_place_the_cursor_left() {
    let mut m = Mesh::new(true);
    m.hotkey(0, hid::KEY_2).unwrap().unwrap();
    m.settle();
    // The cursor moves on computer 2, then a jump leads away and another one back.
    m.s[1].set_last_local_cursor(2, 123.0, 456.0);
    m.hotkey(0, hid::KEY_3).unwrap().unwrap();
    m.settle();
    m.did[1].clear();
    m.hotkey(0, hid::KEY_2).unwrap().unwrap();
    m.settle();
    assert!(m.did[1].contains(&Did::Warp(2, 123.0, 456.0)), "{:?}", m.did[1]);

    // A computer that knows nothing of jumps (0.8.5) lands in the middle of its main display:
    // that is the point the grant names.
    assert_eq!(jump_entry(h(2), &[]), None);
    let displays = [
        seam_proto::DisplayInfo { id: 7, name: String::new(), local_x: -1280, local_y: 0, width: 1280, height: 1024, scale: 1.0, primary: false },
        seam_proto::DisplayInfo { id: 9, name: String::new(), local_x: 0, local_y: 0, width: 1921, height: 1080, scale: 2.0, primary: true },
    ];
    let entry = jump_entry(h(2), &displays).unwrap();
    assert_eq!((entry.display_id, entry.x, entry.y), (9, 960.0, 540.0));
    // The point survives the `f32` of the wire, and an edge crossing never produces it.
    assert!(is_jump_entry(&displays, 9, f64::from(entry.x as f32), f64::from(entry.y as f32)));
    assert!(!is_jump_entry(&displays, 9, 0.0, 540.0) && !is_jump_entry(&displays, 7, 960.0, 540.0));
}

#[test]
fn a_jump_during_a_drag_is_refused_and_nothing_is_dropped() {
    for combine in [true, false] {
        // A drag on this computer's own screen.
        let mut m = Mesh::new(combine);
        m.s[0].on_local_button(Button::Left, true, |_| true);
        let before = m.agreed();
        assert_eq!(m.hotkey(0, hid::KEY_2), Some(Err(JumpRefusal::ButtonHeld)));
        assert_eq!(m.agreed(), before);
        assert!(m.wire.is_empty() && !m.did[0].contains(&Did::LocalButton(Button::Left, false)));
        m.release_modifiers(0);
        m.s[0].on_local_button(Button::Left, false, |_| true);
        assert_eq!(m.hotkey(0, hid::KEY_2), Some(Ok(())));
        m.settle();
        m.release_modifiers(0);

        // A drag on the computer the cursor was sent to.
        let (_, press) = m.s[0].on_local_button(Button::Left, true, |_| true);
        m.act(0, press);
        m.settle();
        let before = m.agreed();
        assert_eq!(m.hotkey(0, hid::KEY_3), Some(Err(JumpRefusal::ButtonHeld)));
        m.settle();
        assert_eq!(m.agreed(), before, "combine {combine}");
    }
}

#[test]
fn a_jump_to_a_computer_that_cannot_take_the_cursor_is_refused_and_not_remembered() {
    let mut m = Mesh::new(true);
    let before = m.agreed();
    assert_eq!(m.s[0].jump_to(centre(2), |_| false), Err(JumpRefusal::Unavailable));
    assert_eq!(m.agreed(), before);
    assert!(m.s[0].local_pointer(), "the refusal changes nothing here");
    // The computer comes back: nothing was queued, the cursor stays.
    m.settle();
    assert_eq!(m.agreed(), before);

    // A computer that cannot capture its own keyboard could not follow the cursor.
    m.s[0].set_capture_active(false, |_| true);
    assert_eq!(m.s[0].jump_to(centre(2), |_| true), Err(JumpRefusal::NoCapture));

    // The choice itself: numbers follow Arrange, next and previous skip what is unavailable.
    let order = jump_order(&layout3());
    assert_eq!(order, [h(1), h(2), h(3)]);
    let awake = |host: HostId| host != h(2);
    assert_eq!(jump_choice(HotkeyAction::Jump(1), &order, h(1), None, awake), JumpChoice::Unavailable(h(2)));
    assert_eq!(jump_choice(HotkeyAction::Jump(3), &order, h(1), None, awake), JumpChoice::NoSuchComputer);
    assert_eq!(jump_choice(HotkeyAction::Next, &order, h(1), None, awake), JumpChoice::To(h(3)));
    assert_eq!(jump_choice(HotkeyAction::Previous, &order, h(1), None, awake), JumpChoice::To(h(3)));
    assert_eq!(jump_choice(HotkeyAction::Back, &order, h(1), None, awake), JumpChoice::Nowhere);
    assert_eq!(jump_choice(HotkeyAction::Back, &order, h(1), Some(h(2)), awake), JumpChoice::Unavailable(h(2)));
    assert_eq!(jump_choice(HotkeyAction::Back, &order, h(1), Some(h(3)), awake), JumpChoice::To(h(3)));
}

#[test]
fn back_returns_to_the_computer_the_cursor_was_on_before() {
    let mut m = Mesh::new(true);
    assert!(m.hotkey(0, hid::KEY_GRAVE).unwrap().is_err(), "nowhere to go back to yet");
    m.hotkey(0, hid::KEY_3).unwrap().unwrap();
    m.settle();
    m.hotkey(0, hid::KEY_GRAVE).unwrap().unwrap();
    m.settle();
    assert_eq!(m.agreed().host, h(1));
    m.hotkey(0, hid::KEY_GRAVE).unwrap().unwrap();
    m.settle();
    assert_eq!(m.agreed().host, h(3));
    // Every computer keeps the same "before", also those that only watched.
    assert_eq!(m.s[1].back_host(), Some(h(1)));
    m.hotkey(0, hid::KEY_RIGHT_BRACKET).unwrap().unwrap();
    m.settle();
    assert_eq!(m.agreed().host, h(1), "next wraps round");
    m.hotkey(0, hid::KEY_LEFT_BRACKET).unwrap().unwrap();
    m.settle();
    assert_eq!(m.agreed().host, h(3));
}

#[test]
fn any_keyboard_can_jump_and_its_computer_then_drives() {
    for combine in [true, false] {
        let mut m = Mesh::new(combine);
        // Computer 2 is not driving: the cursor is on computer 1.
        assert_eq!(m.hotkey(1, hid::KEY_3), Some(Ok(())), "combine {combine}");
        m.settle();
        m.release_modifiers(1);
        assert_eq!(m.agreed().host, h(3));
        assert_eq!(m.agreed().driver, h(2));
        assert!(m.s[0].is_grabbed() && m.s[1].is_grabbed() && !m.s[2].is_grabbed());
        for i in 0..3 {
            assert_eq!(m.keys_down(i), BTreeSet::new(), "computer {i}, combine {combine}: {:?}", m.did[i]);
            assert!(!m.saw_key(i, hid::KEY_3));
        }
        // Its keyboard types there now.
        m.key(1, hid::KEY_A, true);
        m.settle();
        assert_eq!(m.keys_down(2), BTreeSet::from([hid::KEY_A]));
        m.key(1, hid::KEY_A, false);
        m.settle();

        // Computer 3, where the cursor is, jumps home to itself: nothing to do.
        let before = m.agreed();
        assert_eq!(m.hotkey(2, hid::KEY_3), Some(Ok(())));
        m.settle();
        assert_eq!(m.agreed(), before);
    }
}

#[test]
fn a_jump_works_after_an_emergency_release_and_from_a_computer_that_kept_its_devices() {
    let mut m = Mesh::new(true);
    m.hotkey(0, hid::KEY_2).unwrap().unwrap();
    m.settle();
    assert!(m.key(0, hid::KEY_ESCAPE, true));
    m.settle();
    m.key(0, hid::KEY_ESCAPE, false);
    m.release_modifiers(0);
    // The emergency release keeps this computer's devices home. A jump is the user asking
    // for the Space again.
    assert_eq!(m.hotkey(0, hid::KEY_3), Some(Ok(())));
    m.settle();
    m.release_modifiers(0);
    assert_eq!(m.agreed().host, h(3));
    assert!(m.s[0].is_grabbed());
    for i in 0..3 {
        assert_eq!(m.keys_down(i), BTreeSet::new(), "computer {i}: {:?}", m.did[i]);
    }

    // The same after a wake that kept the devices home.
    let mut m = Mesh::new(true);
    m.hotkey(0, hid::KEY_2).unwrap().unwrap();
    m.settle();
    m.release_modifiers(0);
    let kept = m.s[0].keep_input_local();
    m.act(0, kept);
    m.settle();
    assert!(m.s[0].local_pointer());
    assert_eq!(m.hotkey(0, hid::KEY_3), Some(Ok(())));
    m.settle();
    m.release_modifiers(0);
    assert_eq!(m.agreed().host, h(3));
    assert!(m.s[0].is_grabbed());
}

#[test]
fn a_jump_that_races_an_edge_crossing_or_another_jump_ends_in_one_place() {
    for combine in [true, false] {
        // Computer 1 pushes the cursor over its right edge onto 2 in the same instant in which
        // computer 3's keyboard jumps to 3. Each order of arrival ends the same way.
        for jump_first in [true, false] {
            let mut m = Mesh::new(combine);
            let (crossed, crossing) =
                m.s[0].on_local_move_at(&layout3(), Some(1), 799.0, 250.0, 4.0, 0.0, m.now, |_| true);
            assert!(crossed);
            let mut edge = Mesh::new(combine);
            std::mem::swap(&mut edge.wire, &mut m.wire);
            m.act(0, crossing);
            let crossing_wire = std::mem::take(&mut m.wire);
            assert_eq!(m.hotkey(2, hid::KEY_3), Some(Ok(())));
            let jump_wire = std::mem::take(&mut m.wire);
            let (first, second) = if jump_first { (jump_wire, crossing_wire) } else { (crossing_wire, jump_wire) };
            m.wire = first;
            m.wire.extend(second);
            m.settle();
            m.release_modifiers(2);
            let focus = m.agreed();
            // Same epoch on both sides: the higher host ID wins, as for any two focus changes.
            assert_eq!(focus.host, h(3), "combine {combine}, jump first {jump_first}");
            let owners = (0..3).filter(|i| m.s[*i].local_pointer()).count();
            assert_eq!(owners, 1, "exactly one computer shows the cursor");
            for i in 0..3 {
                assert_eq!(m.keys_down(i), BTreeSet::new(), "computer {i}: {:?}", m.did[i]);
            }
        }

        // Two keyboards jump to two different computers at once.
        let mut m = Mesh::new(combine);
        assert_eq!(m.hotkey(0, hid::KEY_2), Some(Ok(())));
        assert_eq!(m.hotkey(2, hid::KEY_3), Some(Ok(())));
        m.settle();
        m.release_modifiers(0);
        m.release_modifiers(2);
        let focus = m.agreed();
        assert!(focus.host == h(2) || focus.host == h(3));
        assert_eq!((0..3).filter(|i| m.s[*i].local_pointer()).count(), 1);
        for i in 0..3 {
            assert_eq!(m.keys_down(i), BTreeSet::new(), "computer {i}: {:?}", m.did[i]);
        }
    }
}

#[test]
fn stay_turns_both_kinds_of_edge_crossing_off_and_nothing_else() {
    for combine in [true, false] {
        // The pinned computer's own mouse.
        let mut m = Mesh::new(combine);
        assert!(m.s[0].set_stay(true));
        assert_eq!(m.s[0].stay(), Stay::On);
        for _ in 0..5 {
            m.now += 50;
            let (crossed, actions) =
                m.s[0].on_local_move_at(&layout3(), Some(1), 799.0, 250.0, 40.0, 0.0, m.now, |_| true);
            assert!(!crossed && actions.is_empty());
        }
        assert_eq!(m.agreed().host, h(1));
        // A click and a key still work on it, and nothing reaches the others.
        assert!(!m.s[0].on_local_button(Button::Left, true, |_| true).0);
        assert!(!m.key(0, hid::KEY_A, true));
        assert!(m.wire.is_empty());
        m.s[0].on_local_button(Button::Left, false, |_| true);

        // Off again: the same push crosses.
        assert!(m.s[0].set_stay(false));
        m.now += 50;
        assert!(m.s[0].on_local_move_at(&layout3(), Some(1), 799.0, 250.0, 40.0, 0.0, m.now, |_| true).0);

        // The pinned computer is driven by another one's mouse.
        let mut m = Mesh::new(combine);
        m.hotkey(0, hid::KEY_2).unwrap().unwrap();
        m.settle();
        m.release_modifiers(0);
        m.now += 5_000;
        assert!(m.s[1].set_stay(true));
        let blocked = m.s[1].on_injected_move_blocked_at(h(1), &layout3(), 2, 799.0, 250.0, Edge::Right, m.now, |_| true);
        assert!(blocked.is_empty());
        assert_eq!(m.agreed().host, h(2));
        m.s[1].set_stay(false);
        let crossing = m.s[1].on_injected_move_blocked_at(h(1), &layout3(), 2, 799.0, 250.0, Edge::Right, m.now, |_| true);
        assert!(!crossing.is_empty(), "with the pin off the same push crosses");
    }
}

#[test]
fn only_the_computer_the_cursor_is_on_can_be_pinned() {
    let mut m = Mesh::new(true);
    assert!(!m.s[1].set_stay(true));
    assert_eq!(m.s[1].stay(), Stay::Off);
    // Nor does a full-screen app on a computer without the cursor hold anything.
    assert!(!m.s[1].set_auto_stay(true));
    assert_eq!(m.s[1].stay(), Stay::Off);
    // When the cursor arrives there, the full-screen app holds it.
    m.hotkey(0, hid::KEY_2).unwrap().unwrap();
    m.settle();
    assert_eq!(m.s[1].stay(), Stay::Auto);
    assert!(m.s[1].set_auto_stay(false));
    assert_eq!(m.s[1].stay(), Stay::Off);
}

/// Every way the cursor can leave a pinned computer ends the pin, so it cannot strand anybody.
#[test]
fn the_pin_ends_whenever_the_cursor_leaves_the_computer() {
    type Leave = fn(&mut Mesh);
    let ways: [(&str, Leave); 9] = [
        ("a jump from its own keyboard", |m| {
            m.hotkey(0, hid::KEY_2).unwrap().unwrap();
        }),
        ("a jump from another keyboard", |m| {
            m.hotkey(2, hid::KEY_3).unwrap().unwrap();
        }),
        ("the emergency release on another computer", |m| {
            for modifier in [CTRL, ALT, SHIFT] {
                m.key(1, modifier, true);
            }
            m.key(1, hid::KEY_ESCAPE, true);
        }),
        ("sleep or lock", |m| {
            let actions = m.s[0].detach_input();
            m.act(0, actions);
        }),
        ("its capture stops", |m| {
            let actions = m.s[0].set_capture_active(false, |_| true);
            m.act(0, actions);
        }),
        ("it keeps its devices home", |m| {
            let actions = m.s[0].keep_input_local();
            m.act(0, actions);
        }),
        ("it leaves the Space", |m| {
            let actions = m.s[0].leave_space();
            m.act(0, actions);
        }),
        ("it joins another Space", |m| {
            let actions = m.s[0].enter_space_as_joiner();
            m.act(0, actions);
        }),
        ("the focus is repaired to another computer", |m| {
            let actions = m.s[0].repair_focus(h(2));
            m.act(0, actions);
        }),
    ];
    for (name, leave) in ways {
        let mut m = Mesh::new(true);
        assert!(m.s[0].set_stay(true));
        leave(&mut m);
        m.settle();
        assert_eq!(m.s[0].stay(), Stay::Off, "{name}");
        assert!(!m.s[0].stay, "{name}: the pin must not come back with the cursor");
    }

    // The other side: the pinned computer drops off the network while the cursor is there.
    // The driver takes the cursor home, as always, and remembers no pin.
    let mut m = Mesh::new(true);
    m.hotkey(0, hid::KEY_2).unwrap().unwrap();
    m.settle();
    m.release_modifiers(0);
    m.s[1].set_stay(true);
    assert!(m.s[0].on_peer_stay(h(2), Stay::On));
    assert_eq!(m.s[0].staying_host(), Some((h(2), false)));
    let actions = m.s[0].on_peer_disconnected(h(2));
    assert!(actions.contains(&FocusAction::SetGrab(false)));
    assert!(m.s[0].local_pointer() && m.s[0].staying_host().is_none());
    assert!(!m.s[0].peer_understands_stay(h(2)), "it announces itself again when it is back");
    // And free to cross again at once.
    m.now += 5_000;
    assert!(m.s[0].on_local_move_at(&layout3(), Some(1), 799.0, 250.0, 40.0, 0.0, m.now, |_| true).0);
}

#[test]
fn the_pin_of_another_computer_is_asked_for_and_shown_without_a_new_message() {
    // The notes are `Motion`s that every version ignores as motion.
    for note in [
        StayNote::State(Stay::Off),
        StayNote::State(Stay::On),
        StayNote::State(Stay::Auto),
        StayNote::Request(true),
        StayNote::Request(false),
    ] {
        let motion = note.into_motion();
        assert_eq!((motion.epoch, motion.seq), (0, 0));
        assert_eq!(StayNote::read(&motion), Some(note));
        assert!(!is_handoff_echo_beacon(&motion));
        // A receiver that knows nothing of notes never applies sequence number zero.
        let mut tracker = ReceiverTracker::new();
        assert_eq!(tracker.apply_motion(h(1), motion, 0), None);
    }
    assert_eq!(StayNote::read(&handoff_echo_beacon()), None);
    assert_eq!(StayNote::read(&Motion { epoch: 3, seq: 9, cum_dx: 4.0, cum_dy: 1.0 }), None);

    let mut m = Mesh::new(false);
    m.hotkey(0, hid::KEY_2).unwrap().unwrap();
    m.settle();
    // Computer 3 neither drives the cursor nor has it: its request is not obeyed.
    assert!(!m.s[1].on_stay_request(h(3), true));
    // Computer 1 drives it.
    assert!(m.s[1].on_stay_request(h(1), true));
    assert_eq!(m.s[1].stay(), Stay::On);
    assert!(!m.s[1].on_stay_request(h(1), true), "asked twice: no change to announce");
    // The others show it once the pinned computer says so.
    assert!(m.s[0].on_peer_stay(h(2), Stay::On));
    assert!(m.s[2].on_peer_stay(h(2), Stay::On));
    assert_eq!(m.s[2].staying_host(), Some((h(2), false)));
    // The cursor leaves by a jump: nobody shows the pin any longer, with no message needed.
    m.hotkey(0, hid::KEY_3).unwrap().unwrap();
    m.settle();
    for (i, session) in m.s.iter().enumerate() {
        assert_eq!(session.staying_host(), None, "computer {i}");
    }
    // A request for a computer that does not have the cursor is not obeyed.
    assert!(!m.s[1].on_stay_request(h(1), true));
}

/// With `set_jump_stay(false)` a session behaves as 0.8.5 did: it is the "old computer" of the
/// mixed-version tests, here and in the engine.
#[test]
fn a_computer_of_0_8_5_ignores_hotkeys_pins_and_notes() {
    let mut m = Mesh::new(true);
    m.s[1].set_jump_stay(false);
    for modifier in [CTRL, ALT, SHIFT] {
        m.key(1, modifier, true);
    }
    m.key(1, hid::KEY_3, true);
    assert!(m.s[1].take_fired_hotkey().is_none());
    assert!(!m.s[1].set_stay(true) && !m.s[1].set_auto_stay(true));
    assert!(!m.s[1].on_peer_stay(h(1), Stay::On));
    assert!(!m.s[1].peer_understands_stay(h(1)));

    // A new computer jumps to it with the two messages 0.8.5 knows, and it lands at the centre
    // (the mesh above substitutes the remembered place only for a computer that knows jumps;
    // here the grant is delivered as 0.8.5 reads it).
    let mut old = FocusSession::new(h(2), Os::MacOs);
    old.set_jump_stay(false);
    old.enter_space_as_joiner();
    old.on_focus_message(FocusState::new(h(1), 1), |_| true);
    let mut new = FocusSession::new(h(1), Os::Windows);
    new.enter_space_as_creator();
    let actions = new.jump_to(centre(2), |_| true).unwrap();
    let grant = actions.iter().find_map(|a| match a {
        FocusAction::SendTcp { message: Message::FocusGrant { driver, epoch, to, display_id, x, y }, .. } => {
            Some((FocusState { host: *to, driver: *driver, epoch: *epoch }, *display_id, f64::from(*x), f64::from(*y)))
        }
        _ => None,
    });
    let (focus, display_id, x, y) = grant.expect("a jump is a FocusGrant");
    let landed = old.on_focus_grant_at(focus, display_id, x, y, 0);
    assert!(landed.contains(&FocusAction::WarpLocal { display_id: 2, x: 400.0, y: 300.0 }));
    assert!(old.is_focus());
    // It never said that it understands a pin, so a new computer does not ask it for one.
    assert!(!new.peer_understands_stay(h(2)));
}

/// The notes that travel as a `Motion` with epoch and sequence number zero share one small code
/// space (`cum_dx`). Two features once chose the same code on separate branches: a Linux
/// computer's platform marker read as "Stay here is on". Every note must be read by its own
/// reader and by no other.
#[test]
fn every_epoch_zero_note_is_read_by_its_own_reader_only() {
    let stay_notes = [
        StayNote::State(Stay::Off),
        StayNote::State(Stay::On),
        StayNote::State(Stay::Auto),
        StayNote::Request(true),
        StayNote::Request(false),
    ];
    for note in stay_notes {
        let motion = note.into_motion();
        assert_eq!(StayNote::read(&motion), Some(note));
        assert!(!is_handoff_echo_beacon(&motion), "{note:?} reads as the echo beacon");
        assert_eq!(platform_from_beacon(&motion), None, "{note:?} reads as a platform marker");
    }

    let echo = handoff_echo_beacon();
    assert!(is_handoff_echo_beacon(&echo));
    assert_eq!(StayNote::read(&echo), None);
    assert_eq!(platform_from_beacon(&echo), None);

    let linux = platform_beacon(Platform::Linux).expect("Linux announces itself");
    assert_eq!(platform_from_beacon(&linux), Some(Platform::Linux));
    assert!(!is_handoff_echo_beacon(&linux));
    assert_eq!(StayNote::read(&linux), None, "the Linux marker reads as a Stay here note");
}
