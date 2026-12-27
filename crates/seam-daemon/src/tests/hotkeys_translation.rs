//! Seam's own hotkeys (jump keys, "Stay here", the emergency release) against shortcut
//! translation on the computer that is controlled. Two engines on loopback with the mock
//! backends, both keyboard kinds, translation on and off. Simulated.
//!
//! A hotkey's modifiers are ordinary keys until its last key goes down, so they do reach the
//! controlled computer, as any modifier does. What must hold: the last key reaches nobody,
//! every key that went down there comes up exactly once, nothing else is pressed because of
//! it, and nothing is pressed on the computer the cursor arrives at.

use super::*;

const HOTKEY_MODS: [u16; 3] = [LCTRL, LALT, LSHIFT];
/// The keys a hotkey ends with by default: computers, back, next, previous, "Stay here".
const HOTKEY_KEYS: [u16; 13] = [
    hid::KEY_1,
    hid::KEY_2,
    hid::KEY_3,
    hid::KEY_4,
    hid::KEY_5,
    hid::KEY_6,
    hid::KEY_7,
    hid::KEY_8,
    hid::KEY_9,
    hid::KEY_0,
    hid::KEY_GRAVE,
    hid::KEY_LEFT_BRACKET,
    hid::KEY_RIGHT_BRACKET,
];

/// Both keyboard kinds, each with translation on and off where the keys arrive.
fn every_pair(label: &str, mut play: impl FnMut(&Pair, Os, bool)) {
    for (controlled, keyboard) in [(Os::Windows, Os::MacOs), (Os::MacOs, Os::Windows)] {
        for translate in [true, false] {
            let p = pair(&format!("{label}-{controlled:?}-{translate}"), controlled, keyboard, translate);
            play(&p, controlled, translate);
        }
    }
}

impl Pair {
    fn keyboard_id(&self) -> Uuid {
        self.keyboard.snapshot().local.id
    }

    /// The key that jumps to the keyboard's own computer.
    fn home_key(&self) -> u16 {
        crate::engine::JUMP_AT_KEY.set(None);
        // Focus can settle before the join has distributed the two displays.
        // Take the number from the very snapshot that both computers agree on.
        let mut slot = None;
        assert!(wait_until(WAIT, || {
            let k = self.keyboard.snapshot();
            let c = self.controlled.snapshot();
            if k.jump_order.len() != 2
                || k.jump_order != c.jump_order
                || k.jump_order != seam_core::hotkeys::jump_order(&k.layout)
                || k.jump_order != seam_core::hotkeys::jump_order(&c.layout)
            {
                return false;
            }
            slot = k.jump_order.iter().position(|id| *id == k.local.id);
            slot.is_some()
        }), "the two computers did not agree on jump numbers");
        hid::KEY_1 + slot.expect("numbered") as u16
    }

    /// Press the modifiers in `mods` that are not down yet, then `key`, and let go of all.
    /// Returns whether Seam took `key` on the keyboard's computer.
    fn hotkey(&self, mods: &[u16], key: u16) -> bool {
        for usage in mods {
            self.source.emit(CapturedEvent::Key { usage: *usage, down: true });
        }
        let taken = self.source.emit(CapturedEvent::Key { usage: key, down: true });
        self.source.emit(CapturedEvent::Key { usage: key, down: false });
        for usage in HOTKEY_MODS.iter().rev() {
            self.source.emit(CapturedEvent::Key { usage: *usage, down: false });
        }
        taken
    }

    /// Everything the controlled computer was asked to do with keys, once it has gone quiet.
    fn settled(&self) -> Vec<InjectedEvent> {
        let mut seen = self.sink.injected().len();
        loop {
            std::thread::sleep(Duration::from_millis(150));
            let now = self.sink.injected().len();
            if now == seen {
                return self.sink.injected();
            }
            seen = now;
        }
    }

    /// Nothing is down on the controlled computer, no hotkey key ever arrived there, and
    /// every key that did arrive is a modifier or, on Windows, the mask key.
    #[track_caller]
    fn nothing_left_behind(&self, controlled: Os, what: &str) -> Vec<(u16, bool)> {
        let events = self.settled();
        let keys = keys_of(&events);
        assert!(held_after(&events).is_empty(), "{what}: keys left down: {keys:02X?}");
        for (usage, _) in &keys {
            assert!(!HOTKEY_KEYS.contains(usage) && *usage != hid::KEY_ESCAPE, "{what}: 0x{usage:02X} arrived: {keys:02X?}");
            let mask = controlled == Os::Windows && *usage == seam_core::hotkeys::MASK_KEY;
            assert!(seam_proto::keymap::is_modifier(*usage) || mask, "{what}: 0x{usage:02X} was pressed: {keys:02X?}");
        }
        assert!(!events.contains(&InjectedEvent::LockScreen), "{what}: the screen was locked");
        self.sink.clear_injected();
        keys
    }

    /// The keyboard's own computer has the cursor, was asked to press nothing, and types for
    /// itself again.
    #[track_caller]
    fn arrived_home_clean(&self, what: &str, selected: u16) {
        let id = self.keyboard_id();
        let old_slot = usize::from(selected - hid::KEY_1);
        let (slot, target) = crate::engine::JUMP_AT_KEY.take().expect("no jump choice observed on the emitting thread");
        let mut active_home = false;
        assert!(
            wait_until(WAIT, || {
                active_home = self.keyboard.snapshot().active_host == id;
                active_home && !self.source.is_grabbed()
            }),
            "{what}: the cursor is not home, active_home={active_home}, grabbed={}, home slot at selection={old_slot}, at key-down={slot:?}, target={target}",
            self.source.is_grabbed()
        );
        assert!(keys_of(&self.source.injected()).is_empty(), "{what}: keys pressed at home: {:?}", self.source.injected());
        assert!(!self.source.emit(CapturedEvent::Key { usage: hid::KEY_A, down: true }), "{what}: typing at home is taken");
        assert!(!self.source.emit(CapturedEvent::Key { usage: hid::KEY_A, down: false }));
    }
}

#[test]
fn a_jump_key_reaches_no_translator_and_leaves_nothing_down() {
    every_pair("hk-jump", |p, controlled, translate| {
        let what = format!("{controlled:?} controlled, translation {translate}");
        let selected = p.home_key();
        assert!(p.hotkey(&HOTKEY_MODS, selected), "{what}: the jump key was not taken");
        p.arrived_home_clean(&what, selected);
        let keys = p.nothing_left_behind(controlled, &what);
        // The modifiers did arrive, as modifiers do, and each came up once.
        assert!(!keys.is_empty(), "{what}");
        // On a Mac nothing but the modifiers; the mask key is for Windows alone.
        if controlled == Os::MacOs {
            assert!(keys.iter().all(|(usage, _)| seam_proto::keymap::is_modifier(*usage)), "{what}: {keys:02X?}");
        }
    });
}

#[test]
fn a_jump_while_a_translated_chord_is_held_leaves_nothing_down_anywhere() {
    every_pair("hk-held", |p, controlled, translate| {
        let what = format!("{controlled:?} controlled, translation {translate}");
        let selected = p.home_key();
        // A chord whose modifier stays down afterwards. From a PC keyboard: Alt+Tab, the app
        // switcher, which a Mac holds open with Command. From a Mac keyboard: Option+Left, a
        // word to the left, which Windows gets as Ctrl+Left.
        p.press(LALT);
        p.stroke(&[if controlled == Os::MacOs { hid::KEY_TAB } else { hid::KEY_LEFT_ARROW }]);
        assert!(p.sink.wait_for_injected(WAIT, |events| keys_of(events).len() >= 3), "{what}: the chord arrived");
        // Alt is still down: add the rest of the jump key.
        assert!(p.hotkey(&[LCTRL, LSHIFT], selected), "{what}: the jump key was not taken");
        p.arrived_home_clean(&what, selected);
        let events = p.settled();
        let keys = keys_of(&events);
        assert!(held_after(&events).is_empty(), "{what}: keys left down: {keys:02X?}");
        assert!(!keys.iter().any(|(usage, _)| HOTKEY_KEYS.contains(usage)), "{what}: {keys:02X?}");
    });
}

#[test]
fn stay_here_does_not_change_translation() {
    every_pair("hk-stay", |p, controlled, translate| {
        let what = format!("{controlled:?} controlled, translation {translate}");
        // What "copy" from this keyboard looks like on the controlled computer.
        let copy = [if controlled == Os::MacOs { LCTRL } else { LGUI }, hid::KEY_C];
        p.stroke(&copy);
        let before = keys_of(&p.settled());
        assert_eq!(before.len(), 4, "{what}: {before:02X?}");
        p.sink.clear_injected();

        assert!(p.hotkey(&HOTKEY_MODS, hid::KEY_0), "{what}: the Stay here key was not taken");
        let controlled_id = p.controlled.snapshot().local.id;
        assert!(
            wait_until(WAIT, || p.controlled.snapshot().stay.is_some_and(|s| s.host == controlled_id)),
            "{what}: the pin is on"
        );
        p.nothing_left_behind(controlled, &what);

        p.stroke(&copy);
        assert_eq!(keys_of(&p.settled()), before, "{what}: copy changed under the pin");
        p.sink.clear_injected();

        assert!(p.hotkey(&HOTKEY_MODS, hid::KEY_0), "{what}");
        assert!(wait_until(WAIT, || p.controlled.snapshot().stay.is_none()), "{what}: the pin is off");
        p.nothing_left_behind(controlled, &what);
        p.stroke(&copy);
        assert_eq!(keys_of(&p.settled()), before, "{what}: copy changed after the pin");
    });
}

#[test]
fn the_emergency_release_wins_over_a_translated_chord_and_a_pin() {
    every_pair("hk-emergency", |p, controlled, translate| {
        let what = format!("{controlled:?} controlled, translation {translate}");
        assert!(p.hotkey(&HOTKEY_MODS, hid::KEY_0), "{what}");
        assert!(wait_until(WAIT, || p.controlled.snapshot().stay.is_some()), "{what}: the pin is on");
        p.settled();
        p.sink.clear_injected();
        // A chord held open, then Ctrl+Alt+Shift+Esc on the same keyboard.
        p.press(LALT);
        p.stroke(&[if controlled == Os::MacOs { hid::KEY_TAB } else { hid::KEY_LEFT_ARROW }]);
        assert!(p.sink.wait_for_injected(WAIT, |events| keys_of(events).len() >= 3), "{what}: the chord arrived");
        p.hotkey(&[LCTRL, LSHIFT], hid::KEY_ESCAPE);
        let id = p.keyboard_id();
        assert!(
            wait_until(WAIT, || p.keyboard.snapshot().active_host == id && !p.source.is_grabbed()),
            "{what}: the cursor is not home"
        );
        assert!(wait_until(WAIT, || p.controlled.snapshot().stay.is_none()), "{what}: the pin ended");
        let events = p.settled();
        let keys = keys_of(&events);
        assert!(held_after(&events).is_empty(), "{what}: keys left down: {keys:02X?}");
        assert!(!keys.iter().any(|(usage, _)| *usage == hid::KEY_ESCAPE), "{what}: Esc arrived: {keys:02X?}");
    });
}
