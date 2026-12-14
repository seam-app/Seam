//! Shortcut translation through two engines on loopback, with the mock backends. Simulated:
//! what the mock records is what Seam asks the operating system to do, not what a real system
//! does with it.

use std::collections::BTreeSet;

use super::*;
use crate::mock::MockHandle;

const LCTRL: u16 = hid::KEY_LEFT_CONTROL;
const LSHIFT: u16 = hid::KEY_LEFT_SHIFT;
const LALT: u16 = hid::KEY_LEFT_ALT;
const LGUI: u16 = hid::KEY_LEFT_GUI;
const RALT: u16 = hid::KEY_RIGHT_ALT;

const WAIT: Duration = Duration::from_secs(5);

/// Seam's own hotkeys against translation: the same pair of computers.
#[path = "hotkeys_translation.rs"]
mod with_hotkeys;

/// A computer that has the cursor and one whose keyboard types on it.
struct Pair {
    controlled: Engine,
    sink: MockHandle,
    keyboard: Engine,
    source: MockHandle,
    dirs: [PathBuf; 2],
}

impl Drop for Pair {
    fn drop(&mut self) {
        self.keyboard.shutdown();
        self.controlled.shutdown();
        for dir in &self.dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn set_translation(engine: &Engine, on: bool) {
    let mut options = engine.snapshot().options;
    options.shortcut_translation = on;
    engine.set_options(options);
}

fn pair(label: &str, controlled_os: Os, keyboard_os: Os, translate: bool) -> Pair {
    let dirs = [temp_config_dir(&format!("{label}-c")), temp_config_dir(&format!("{label}-k"))];
    let (controlled_id, keyboard_id) = (Uuid::new_v4(), Uuid::new_v4());
    let (sink, backend) = MockPlatform::with_os(controlled_os, vec![display(1, 1920, 1080)]);
    let controlled =
        Engine::start_with_backend(dirs[0].clone(), backend, loopback_start_opts(controlled_id, "Controlled"))
            .unwrap();
    let (source, backend) = MockPlatform::with_os(keyboard_os, vec![display(2, 1920, 1080)]);
    let keyboard =
        Engine::start_with_backend(dirs[1].clone(), backend, loopback_start_opts(keyboard_id, "Keyboard"))
            .unwrap();
    let code = controlled.create_space("Shortcuts", None).unwrap();
    keyboard.join_space_at(&code, None, &[controlled.listen_addr().unwrap()]).unwrap();
    assert!(wait_until(WAIT, || {
        let (c, k) = (controlled.snapshot(), keyboard.snapshot());
        c.peers.iter().any(|p| p.id == keyboard_id && p.online)
            && k.peers.iter().any(|p| p.id == controlled_id && p.online)
            && c.active_host == controlled_id
            && k.active_host == controlled_id
            && source.is_grabbed()
    }));
    if translate {
        set_translation(&controlled, true);
    }
    sink.clear_injected();
    Pair { controlled, sink, keyboard, source, dirs }
}

fn keys_of(events: &[InjectedEvent]) -> Vec<(u16, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            InjectedEvent::Key { usage, down } => Some((*usage, *down)),
            _ => None,
        })
        .collect()
}

/// The keys that are down after `events`. Fails on a key that goes down twice or up without
/// being down: the operating system would see exactly that.
fn held_after(events: &[InjectedEvent]) -> BTreeSet<u16> {
    let mut held = BTreeSet::new();
    for (usage, down) in keys_of(events) {
        if down {
            assert!(held.insert(usage), "0x{usage:02X} went down twice: {events:?}");
        } else {
            assert!(held.remove(&usage), "0x{usage:02X} went up without being down: {events:?}");
        }
    }
    held
}

impl Pair {
    fn press(&self, usage: u16) {
        assert!(self.source.emit(CapturedEvent::Key { usage, down: true }));
    }

    fn release(&self, usage: u16) {
        self.source.emit(CapturedEvent::Key { usage, down: false });
    }

    fn stroke(&self, keys: &[u16]) {
        for key in keys {
            self.press(*key);
        }
        for key in keys.iter().rev() {
            self.release(*key);
        }
    }

    /// Wait until the controlled computer was asked for exactly these keys, then forget them.
    #[track_caller]
    fn expect(&self, want: &[(u16, bool)]) {
        let arrived = self.sink.wait_for_injected(WAIT, |events| keys_of(events).len() >= want.len());
        // Anything that would still follow has a moment to show up.
        std::thread::sleep(Duration::from_millis(60));
        let got = keys_of(&self.sink.injected());
        assert!(arrived && got == want, "wanted {want:02X?}\n   got {got:02X?}");
        self.sink.clear_injected();
    }
}

const D: bool = true;
const U: bool = false;

#[test]
fn a_mac_keyboard_keeps_its_shortcuts_on_windows() {
    let p = pair("sc-mac-win", Os::Windows, Os::MacOs, true);
    // Command+C copies. The Space layout is the default (positional): the key arrives as Alt
    // and is recognised as Command all the same.
    p.stroke(&[LGUI, hid::KEY_C]);
    p.expect(&[(LCTRL, D), (hid::KEY_C, D), (hid::KEY_C, U), (LCTRL, U)]);

    // Command+Tab is Alt+Tab, and Alt stays down while Command does.
    p.press(LGUI);
    p.stroke(&[hid::KEY_TAB]);
    p.stroke(&[hid::KEY_TAB]);
    p.release(LGUI);
    p.expect(&[
        (LCTRL, D),
        (LCTRL, U),
        (LALT, D),
        (hid::KEY_TAB, D),
        (hid::KEY_TAB, U),
        (hid::KEY_TAB, D),
        (hid::KEY_TAB, U),
        (LALT, U),
    ]);

    // Option+Left is Ctrl+Left, and Windows never sees Alt alone.
    p.stroke(&[LALT, hid::KEY_LEFT_ARROW]);
    p.expect(&[(LALT, D), (LCTRL, D), (LALT, U), (hid::KEY_LEFT_ARROW, D), (hid::KEY_LEFT_ARROW, U), (LCTRL, U)]);

    // Control+Command+Q locks the screen. Windows reserves Win+L, so Seam asks the system.
    p.stroke(&[LCTRL, LGUI, hid::KEY_Q]);
    assert!(p.sink.wait_for_injected(WAIT, |events| events.contains(&InjectedEvent::LockScreen)));
    p.expect(&[(LCTRL, D), (LCTRL, U)]);

    // The same under the other Space layouts.
    for layout in [ModifierLayout::CtrlCmdSwap, ModifierLayout::None] {
        let mut options = p.controlled.snapshot().options;
        options.modifier_layout = layout;
        p.controlled.set_options(options);
        assert!(wait_until(WAIT, || p.keyboard.snapshot().options.modifier_layout == layout));
        p.sink.clear_injected();
        p.stroke(&[LGUI, hid::KEY_V]);
        p.expect(&[(LCTRL, D), (hid::KEY_V, D), (hid::KEY_V, U), (LCTRL, U)]);
    }
}

#[test]
fn a_pc_keyboard_keeps_its_shortcuts_on_a_mac() {
    let p = pair("sc-win-mac", Os::MacOs, Os::Windows, true);
    p.stroke(&[LCTRL, hid::KEY_C]);
    p.expect(&[(LGUI, D), (hid::KEY_C, D), (hid::KEY_C, U), (LGUI, U)]);

    // Alt+Tab is Command+Tab, held.
    p.press(LALT);
    p.stroke(&[hid::KEY_TAB]);
    p.press(LSHIFT);
    p.stroke(&[hid::KEY_TAB]);
    p.release(LSHIFT);
    p.release(LALT);
    p.expect(&[
        (LALT, D),
        (LALT, U),
        (LGUI, D),
        (hid::KEY_TAB, D),
        (hid::KEY_TAB, U),
        (LSHIFT, D),
        (hid::KEY_TAB, D),
        (hid::KEY_TAB, U),
        (LSHIFT, U),
        (LGUI, U),
    ]);

    // Home is Command+Left, and Command goes up with it.
    p.stroke(&[hid::KEY_HOME]);
    p.expect(&[(LGUI, D), (hid::KEY_LEFT_ARROW, D), (hid::KEY_LEFT_ARROW, U), (LGUI, U)]);

    // The Windows key alone opens Spotlight.
    p.stroke(&[LGUI]);
    p.expect(&[(LCTRL, D), (LCTRL, U), (LGUI, D), (hid::KEY_SPACE, D), (hid::KEY_SPACE, U), (LGUI, U)]);

    // A key repeats as the key it became.
    p.press(LCTRL);
    p.press(hid::KEY_BACKSPACE);
    assert!(p.source.emit(CapturedEvent::Key { usage: hid::KEY_BACKSPACE, down: true }));
    assert!(p.sink.wait_for_injected(WAIT, |events| {
        events.contains(&InjectedEvent::KeyRepeat { usage: hid::KEY_BACKSPACE })
    }));
    p.release(hid::KEY_BACKSPACE);
    p.release(LCTRL);
    p.expect(&[(LGUI, D), (LGUI, U), (LALT, D), (hid::KEY_BACKSPACE, D), (hid::KEY_BACKSPACE, U), (LALT, U)]);
}

/// The option is off unless it is turned on, and then nothing is different from 0.8.5: the
/// keys are injected as the Space layout sends them. It is also this computer's alone: the
/// other computer sees no change in what it is told, and turning it on over there changes
/// nothing here.
#[test]
fn off_by_default_and_then_keys_arrive_exactly_as_before() {
    let p = pair("sc-off", Os::Windows, Os::MacOs, false);
    assert!(!p.controlled.snapshot().options.shortcut_translation);
    assert!(!crate::config::Options::default().shortcut_translation);
    let old: crate::config::Options = serde_json::from_str("{}").unwrap();
    assert!(!old.shortcut_translation);

    let script: &[&[u16]] = &[
        &[LGUI, hid::KEY_C],
        &[LALT, hid::KEY_LEFT_ARROW],
        &[LGUI, hid::KEY_TAB],
        &[LCTRL, LGUI, hid::KEY_Q],
        &[LGUI, LSHIFT, hid::KEY_3],
        &[RALT, hid::KEY_E],
        &[LGUI],
    ];
    // Positional, as 0.8.5 has it: Command is Alt, Option is the Windows key.
    let positional = |usage: u16| match usage {
        LGUI => LALT,
        LALT => LGUI,
        RALT => hid::KEY_RIGHT_GUI,
        other => other,
    };
    let run = |p: &Pair| {
        for chord in script {
            p.stroke(chord);
            let mut want: Vec<(u16, bool)> = chord.iter().map(|k| (positional(*k), D)).collect();
            want.extend(chord.iter().rev().map(|k| (positional(*k), U)));
            p.expect(&want);
        }
        assert!(!p.sink.injected().contains(&InjectedEvent::LockScreen));
    };
    run(&p);

    // Turned on where the keyboard is, not where the keys land: still nothing.
    let before = serde_json::to_value(p.controlled.snapshot().options).unwrap();
    set_translation(&p.keyboard, true);
    run(&p);
    assert_eq!(serde_json::to_value(p.controlled.snapshot().options).unwrap(), before);

    // Turned on here: the other computer's view of the Space does not move.
    let peer_space = serde_json::to_value(p.keyboard.snapshot().space).unwrap();
    let peer_options = serde_json::to_value(p.keyboard.snapshot().options).unwrap();
    set_translation(&p.controlled, true);
    p.stroke(&[LGUI, hid::KEY_C]);
    p.expect(&[(LCTRL, D), (hid::KEY_C, D), (hid::KEY_C, U), (LCTRL, U)]);
    assert_eq!(serde_json::to_value(p.keyboard.snapshot().space).unwrap(), peer_space);
    assert_eq!(serde_json::to_value(p.keyboard.snapshot().options).unwrap(), peer_options);
    assert_eq!(serde_json::to_value(p.controlled.snapshot().options).unwrap()["shortcutTranslation"], true);

    // And off again.
    set_translation(&p.controlled, false);
    run(&p);
}

#[test]
fn the_option_survives_a_restart() {
    let dir = temp_config_dir("sc-save");
    let mut config = crate::config::Config::load_or_create(&dir, None, None).unwrap();
    assert!(!config.options.shortcut_translation);
    config.options.shortcut_translation = true;
    config.save(&dir).unwrap();
    let reloaded = crate::config::Config::load_or_create(&dir, None, None).unwrap();
    assert!(reloaded.options.shortcut_translation);
    let json = serde_json::to_value(&reloaded.options).unwrap();
    assert_eq!(json["shortcutTranslation"], true);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What can end a held chord from outside the keyboard.
#[derive(Debug, Clone, Copy)]
enum Ending {
    /// The other computer goes away.
    LinkEnds,
    /// The cursor is taken back to the keyboard's computer (the emergency path does the same).
    CursorLeaves,
    TurnedOff,
    /// The user lets go by hand, modifiers first.
    ByHand,
}

#[test]
fn a_held_chord_never_leaves_a_key_down() {
    let endings = [Ending::LinkEnds, Ending::CursorLeaves, Ending::TurnedOff, Ending::ByHand];
    // Under every Space layout: the key that arrives for Command is a different one in each,
    // and under the positional one it happens to be the Alt that is held for the chord.
    let layouts = [ModifierLayout::None, ModifierLayout::Positional, ModifierLayout::CtrlCmdSwap];
    for (ending, layout) in endings.into_iter().flat_map(|e| layouts.map(|l| (e, l))) {
        // Command+Shift+Tab from a Mac: Alt+Shift+Tab is down on Windows.
        let p = pair("sc-held", Os::Windows, Os::MacOs, true);
        let mut options = p.controlled.snapshot().options;
        options.modifier_layout = layout;
        p.controlled.set_options(options);
        assert!(wait_until(WAIT, || p.keyboard.snapshot().options.modifier_layout == layout));
        let ending_name = format!("{ending:?} under {layout:?}");
        for key in [LGUI, LSHIFT, hid::KEY_TAB] {
            p.press(key);
        }
        assert!(p.sink.wait_for_injected(WAIT, |events| events.contains(&InjectedEvent::Key { usage: hid::KEY_TAB, down: true })));
        let chord = p.sink.injected();
        assert_eq!(held_after(&chord), BTreeSet::from([LALT, LSHIFT, hid::KEY_TAB]), "{ending_name}");
        match ending {
            Ending::LinkEnds => p.keyboard.shutdown(),
            Ending::CursorLeaves => p.keyboard.force_local(),
            Ending::TurnedOff => set_translation(&p.controlled, false),
            Ending::ByHand => {
                for key in [LGUI, LSHIFT, hid::KEY_TAB] {
                    p.release(key);
                }
            }
        }
        assert!(
            p.sink.wait_for_injected(WAIT, |events| keys_of(events).iter().filter(|(_, down)| !down).count() >= 4),
            "{ending_name}: {:?}",
            p.sink.injected()
        );
        // The hand lets go afterwards, when the keys are no longer this computer's business.
        if !matches!(ending, Ending::ByHand | Ending::LinkEnds) {
            for key in [hid::KEY_TAB, LSHIFT, LGUI] {
                p.release(key);
            }
        }
        std::thread::sleep(Duration::from_millis(150));
        let all = p.sink.injected();
        assert!(held_after(&all).is_empty(), "{ending_name}: left down {:?}\n{all:?}", held_after(&all));
        // Nothing was pressed to get there.
        assert!(
            keys_of(&all[chord.len()..]).iter().all(|(_, down)| !down),
            "{ending_name}: a press after the chord ended: {:?}",
            &all[chord.len()..]
        );
        assert!(!all.contains(&InjectedEvent::LockScreen));
    }
}

/// A Windows key that is held when the link ends was not tapped: Spotlight must not open.
#[test]
fn a_release_made_up_by_seam_presses_nothing() {
    for ending in [Ending::LinkEnds, Ending::CursorLeaves, Ending::TurnedOff] {
        let p = pair("sc-tap", Os::MacOs, Os::Windows, true);
        p.press(LGUI);
        assert!(p.sink.wait_for_injected(WAIT, |events| events.contains(&InjectedEvent::Key { usage: LCTRL, down: true })));
        match ending {
            Ending::LinkEnds => p.keyboard.shutdown(),
            Ending::CursorLeaves => p.keyboard.force_local(),
            _ => set_translation(&p.controlled, false),
        }
        assert!(p.sink.wait_for_injected(WAIT, |events| events.contains(&InjectedEvent::Key { usage: LCTRL, down: false })));
        if !matches!(ending, Ending::LinkEnds) {
            p.release(LGUI);
        }
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(keys_of(&p.sink.injected()), vec![(LCTRL, D), (LCTRL, U)], "{ending:?}");
    }
}

/// Turning the option on while keys are down under the old rules lets go of them first.
#[test]
fn turning_it_on_under_held_keys_releases_them() {
    let p = pair("sc-on-held", Os::Windows, Os::MacOs, false);
    p.press(LGUI);
    p.press(hid::KEY_C);
    assert!(p.sink.wait_for_injected(WAIT, |events| events.contains(&InjectedEvent::Key { usage: hid::KEY_C, down: true })));
    assert_eq!(held_after(&p.sink.injected()), BTreeSet::from([LALT, hid::KEY_C]));
    set_translation(&p.controlled, true);
    assert!(held_after(&p.sink.injected()).is_empty(), "{:?}", p.sink.injected());
    p.release(hid::KEY_C);
    p.release(LGUI);
    // The next chord is translated.
    p.stroke(&[LGUI, hid::KEY_C]);
    assert!(p.sink.wait_for_injected(WAIT, |events| {
        keys_of(events).ends_with(&[(LCTRL, D), (hid::KEY_C, D), (hid::KEY_C, U), (LCTRL, U)])
    }));
    let all = keys_of(&p.sink.injected());
    assert_eq!(all.iter().filter(|(_, down)| *down).count(), 4, "{all:02X?}");
}

/// Typing through the whole path: the keys that select a character arrive as they were sent.
#[test]
fn typing_arrives_unchanged_with_translation_on() {
    for (controlled_os, keyboard_os) in [(Os::Windows, Os::MacOs), (Os::MacOs, Os::Windows)] {
        let p = pair("sc-typing", controlled_os, keyboard_os, true);
        // The layout that leaves modifiers alone, so that the expectation is the input itself.
        let mut options = p.controlled.snapshot().options;
        options.modifier_layout = ModifierLayout::None;
        p.controlled.set_options(options);
        assert!(wait_until(WAIT, || p.keyboard.snapshot().options.modifier_layout == ModifierLayout::None));
        p.sink.clear_injected();
        let chords: &[&[u16]] = &[
            &[hid::KEY_A],
            &[LSHIFT, hid::KEY_A],
            &[RALT, hid::KEY_E],
            &[RALT, LSHIFT, hid::KEY_2],
            &[hid::KEY_NON_US_BACKSLASH],
            &[LSHIFT, hid::KEY_INTERNATIONAL1],
            &[hid::KEY_GRAVE],
            &[hid::KEY_LANG1],
            &[hid::KEY_SPACE],
            &[hid::KEY_ENTER],
        ];
        for chord in chords {
            p.stroke(chord);
            let mut want: Vec<(u16, bool)> = chord.iter().map(|k| (*k, D)).collect();
            want.extend(chord.iter().rev().map(|k| (*k, U)));
            p.expect(&want);
        }
    }
}
