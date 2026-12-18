//! Seam's own keyboard hotkeys: going to a computer without moving the mouse ("jump keys") and
//! keeping the cursor on the computer it is on ("stay here").
//!
//! Everything here is independent of the operating system. A hotkey is a set of modifiers and
//! one other key, both by position on the keyboard (USB HID usages), so it is the same physical
//! keys on every layout. It is matched on the computer whose keyboard is pressed, before any
//! modifier mapping between systems.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use seam_proto::keymap::{self, hid};
use seam_proto::{HostId, Layout, Os};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const MOD_CTRL: u8 = 1;
pub const MOD_ALT: u8 = 2;
pub const MOD_SHIFT: u8 = 4;
pub const MOD_META: u8 = 8;

/// How many "go to computer N" hotkeys there are.
pub const JUMP_SLOTS: usize = 9;

/// Pressed and released once on a Windows computer that holds a hotkey's modifiers when Seam
/// swallows the hotkey's key. Windows acts on some modifiers when they are released with no
/// key in between (Start menu for Win, menu bar for Alt, the input language for Alt+Shift and
/// Ctrl+Shift), and a swallowed key does not count as one. F24 exists on no common keyboard.
pub const MASK_KEY: u16 = hid::KEY_F24;

const MODIFIER_NAMES: [(u8, &str); 4] =
    [(MOD_CTRL, "Ctrl"), (MOD_ALT, "Alt"), (MOD_SHIFT, "Shift"), (MOD_META, "Meta")];

/// Keys by the names web pages use for physical keys (`KeyboardEvent.code`), which is what the
/// settings page records. Letters, digits and function keys are generated in [`key_name`].
const NAMED_KEYS: &[(&str, u16)] = &[
    ("Enter", hid::KEY_ENTER),
    ("Escape", hid::KEY_ESCAPE),
    ("Backspace", hid::KEY_BACKSPACE),
    ("Tab", hid::KEY_TAB),
    ("Space", hid::KEY_SPACE),
    ("Minus", hid::KEY_MINUS),
    ("Equal", hid::KEY_EQUAL),
    ("BracketLeft", hid::KEY_LEFT_BRACKET),
    ("BracketRight", hid::KEY_RIGHT_BRACKET),
    ("Backslash", hid::KEY_BACKSLASH),
    ("Semicolon", hid::KEY_SEMICOLON),
    ("Quote", hid::KEY_QUOTE),
    ("Backquote", hid::KEY_GRAVE),
    ("Comma", hid::KEY_COMMA),
    ("Period", hid::KEY_PERIOD),
    ("Slash", hid::KEY_SLASH),
    ("IntlBackslash", hid::KEY_NON_US_BACKSLASH),
    ("PrintScreen", hid::KEY_PRINT_SCREEN),
    ("ScrollLock", hid::KEY_SCROLL_LOCK),
    ("Pause", hid::KEY_PAUSE),
    ("Insert", hid::KEY_INSERT),
    ("Home", hid::KEY_HOME),
    ("PageUp", hid::KEY_PAGE_UP),
    ("Delete", hid::KEY_DELETE),
    ("End", hid::KEY_END),
    ("PageDown", hid::KEY_PAGE_DOWN),
    ("ArrowRight", hid::KEY_RIGHT_ARROW),
    ("ArrowLeft", hid::KEY_LEFT_ARROW),
    ("ArrowDown", hid::KEY_DOWN_ARROW),
    ("ArrowUp", hid::KEY_UP_ARROW),
    ("NumpadDivide", hid::KEY_KP_DIVIDE),
    ("NumpadMultiply", hid::KEY_KP_MULTIPLY),
    ("NumpadSubtract", hid::KEY_KP_MINUS),
    ("NumpadAdd", hid::KEY_KP_PLUS),
    ("NumpadEnter", hid::KEY_KP_ENTER),
    ("NumpadDecimal", hid::KEY_KP_DECIMAL),
];

fn key_name(usage: u16) -> Option<String> {
    Some(match usage {
        hid::KEY_A..=hid::KEY_Z => format!("Key{}", (b'A' + (usage - hid::KEY_A) as u8) as char),
        hid::KEY_1..=hid::KEY_9 => format!("Digit{}", usage - hid::KEY_1 + 1),
        hid::KEY_0 => "Digit0".into(),
        hid::KEY_F1..=hid::KEY_F12 => format!("F{}", usage - hid::KEY_F1 + 1),
        hid::KEY_F13..=hid::KEY_F24 => format!("F{}", usage - hid::KEY_F13 + 13),
        hid::KEY_KP_1..=hid::KEY_KP_9 => format!("Numpad{}", usage - hid::KEY_KP_1 + 1),
        hid::KEY_KP_0 => "Numpad0".into(),
        _ => NAMED_KEYS.iter().find(|(_, u)| *u == usage)?.0.into(),
    })
}

fn key_usage(name: &str) -> Option<u16> {
    let number = |prefix: &str| name.strip_prefix(prefix)?.parse::<u16>().ok();
    if let Some(letter) = name.strip_prefix("Key") {
        let &[c] = letter.as_bytes() else { return None };
        return c.is_ascii_uppercase().then(|| hid::KEY_A + u16::from(c - b'A'));
    }
    if let Some(n) = number("Digit") {
        return match n {
            0 => Some(hid::KEY_0),
            1..=9 => Some(hid::KEY_1 + n - 1),
            _ => None,
        };
    }
    if let Some(n) = number("Numpad") {
        return match n {
            0 => Some(hid::KEY_KP_0),
            1..=9 => Some(hid::KEY_KP_1 + n - 1),
            _ => None,
        };
    }
    if let Some(n) = number("F") {
        return match n {
            1..=12 => Some(hid::KEY_F1 + n - 1),
            13..=24 => Some(hid::KEY_F13 + n - 13),
            _ => None,
        };
    }
    NAMED_KEYS.iter().find(|(n, _)| *n == name).map(|(_, u)| *u)
}

/// Why a combination cannot be a hotkey. The text is the code the settings page receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChordError {
    /// Not of the form `Ctrl+Alt+Shift+Meta+<key>`, or a key Seam has no name for.
    Unknown,
    /// No Ctrl, Alt or Win/Command in it: it would take a key away from typing.
    NeedsModifier,
    /// `Ctrl+Alt+Shift+Esc` is the emergency release and `Ctrl+Alt+Delete` belongs to Windows.
    Reserved,
    /// Another Seam hotkey already uses it.
    InUse(HotkeyAction),
}

impl fmt::Display for ChordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown => f.write_str("hotkey:unknown"),
            Self::NeedsModifier => f.write_str("hotkey:needsModifier"),
            Self::Reserved => f.write_str("hotkey:reserved"),
            Self::InUse(action) => write!(f, "hotkey:inUse:{action}"),
        }
    }
}

impl std::error::Error for ChordError {}

/// Modifiers (a set of `MOD_*` bits) and one key that is not a modifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Chord {
    pub mods: u8,
    pub key: u16,
}

impl Chord {
    pub const fn new(mods: u8, key: u16) -> Self {
        Self { mods, key }
    }

    /// Whether this combination may be a hotkey at all (not whether it is free).
    pub fn check(self) -> Result<(), ChordError> {
        if keymap::is_modifier(self.key) || key_name(self.key).is_none() || self.mods > 15 {
            return Err(ChordError::Unknown);
        }
        let all_three = MOD_CTRL | MOD_ALT | MOD_SHIFT;
        if (self.key == hid::KEY_ESCAPE && self.mods & all_three == all_three)
            || (self.key == hid::KEY_DELETE && self.mods == MOD_CTRL | MOD_ALT)
        {
            return Err(ChordError::Reserved);
        }
        // F13 to F24 type nothing and are made for this; every other key needs a modifier that
        // is not Shift, or it could no longer be typed.
        let spare_key = (hid::KEY_F13..=hid::KEY_F23).contains(&self.key);
        if self.mods & (MOD_CTRL | MOD_ALT | MOD_META) == 0 && !spare_key {
            return Err(ChordError::NeedsModifier);
        }
        if self.key == MASK_KEY {
            return Err(ChordError::Reserved);
        }
        Ok(())
    }
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (bit, name) in MODIFIER_NAMES {
            if self.mods & bit != 0 {
                write!(f, "{name}+")?;
            }
        }
        f.write_str(&key_name(self.key).unwrap_or_else(|| "Unknown".into()))
    }
}

impl FromStr for Chord {
    type Err = ChordError;

    fn from_str(text: &str) -> Result<Self, ChordError> {
        let mut parts: Vec<&str> = text.split('+').collect();
        let key = key_usage(parts.pop().unwrap_or_default()).ok_or(ChordError::Unknown)?;
        let mut mods = 0;
        for part in parts {
            let (bit, _) = MODIFIER_NAMES
                .iter()
                .find(|(_, name)| *name == part)
                .ok_or(ChordError::Unknown)?;
            if mods & bit != 0 {
                return Err(ChordError::Unknown);
            }
            mods |= bit;
        }
        let chord = Self { mods, key };
        chord.check()?;
        Ok(chord)
    }
}

/// What a hotkey does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HotkeyAction {
    /// Go to the computer with this number (from 0) in [`jump_order`].
    Jump(u8),
    Next,
    Previous,
    /// Go to the computer the cursor was on before.
    Back,
    /// Keep the cursor on the computer it is on, or stop doing so.
    Stay,
    /// Open the clipboard history of the computer the cursor is on.
    Clipboard,
}

impl HotkeyAction {
    /// Every action, in the order the settings page lists them and conflicts are resolved in.
    pub fn all() -> impl Iterator<Item = Self> {
        (0..JUMP_SLOTS as u8)
            .map(Self::Jump)
            .chain([Self::Next, Self::Previous, Self::Back, Self::Stay, Self::Clipboard])
    }
}

impl fmt::Display for HotkeyAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Jump(n) => write!(f, "jump{}", n + 1),
            Self::Next => f.write_str("next"),
            Self::Previous => f.write_str("previous"),
            Self::Back => f.write_str("back"),
            Self::Stay => f.write_str("stay"),
            Self::Clipboard => f.write_str("clipboard"),
        }
    }
}

impl FromStr for HotkeyAction {
    type Err = ChordError;

    fn from_str(text: &str) -> Result<Self, ChordError> {
        Self::all().find(|action| action.to_string() == text).ok_or(ChordError::Unknown)
    }
}

/// One hotkey in the saved settings: a combination, or none. Saved as text such as
/// `"Ctrl+Alt+Shift+Digit1"` or `null`. Text that is not a usable combination reads as none, so
/// a hand-edited settings file can lose a hotkey but never stops Seam from starting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Slot(pub Option<Chord>);

impl Serialize for Slot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Some(chord) => serializer.serialize_some(&chord.to_string()),
            None => serializer.serialize_none(),
        }
    }
}

impl<'de> Deserialize<'de> for Slot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Option::<String>::deserialize(deserializer)?;
        Ok(Self(text.and_then(|t| t.parse().ok())))
    }
}

/// The hotkeys of one computer. They belong to its keyboard and are not sent to others.
///
/// A missing field reads as its default, an explicit `null` as "none".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Hotkeys {
    /// "Go to computer N", in [`jump_order`]. Always [`JUMP_SLOTS`] long after [`Self::tidy`].
    pub jump: Vec<Slot>,
    pub next: Slot,
    pub previous: Slot,
    pub back: Slot,
    pub stay: Slot,
    /// Live only while the clipboard history is on.
    pub clipboard: Slot,
}

impl Default for Hotkeys {
    /// Ctrl+Alt+Shift with the number row: the digits go to a computer, the key left of `1`
    /// goes back, `0` keeps the cursor here, and the two bracket keys step to the next and the
    /// previous computer. Backslash, beside the brackets, opens the clipboard history.
    /// Ctrl+Alt+Shift is the family of the emergency release, and no hotkey of Windows or macOS
    /// and none of the common apps we checked uses it with these keys.
    fn default() -> Self {
        let family = MOD_CTRL | MOD_ALT | MOD_SHIFT;
        let slot = |key| Slot(Some(Chord::new(family, key)));
        Self {
            jump: (0..JUMP_SLOTS as u16).map(|n| slot(hid::KEY_1 + n)).collect(),
            next: slot(hid::KEY_RIGHT_BRACKET),
            previous: slot(hid::KEY_LEFT_BRACKET),
            back: slot(hid::KEY_GRAVE),
            stay: slot(hid::KEY_0),
            clipboard: slot(hid::KEY_BACKSLASH),
        }
    }
}

impl Hotkeys {
    /// No hotkey at all.
    pub fn none() -> Self {
        Self {
            jump: vec![Slot(None); JUMP_SLOTS],
            next: Slot(None),
            previous: Slot(None),
            back: Slot(None),
            stay: Slot(None),
            clipboard: Slot(None),
        }
    }

    pub fn get(&self, action: HotkeyAction) -> Option<Chord> {
        match action {
            HotkeyAction::Jump(n) => self.jump.get(usize::from(n)).and_then(|slot| slot.0),
            HotkeyAction::Next => self.next.0,
            HotkeyAction::Previous => self.previous.0,
            HotkeyAction::Back => self.back.0,
            HotkeyAction::Stay => self.stay.0,
            HotkeyAction::Clipboard => self.clipboard.0,
        }
    }

    fn put(&mut self, action: HotkeyAction, chord: Option<Chord>) {
        match action {
            HotkeyAction::Jump(n) => {
                if let Some(slot) = self.jump.get_mut(usize::from(n)) {
                    slot.0 = chord;
                }
            }
            HotkeyAction::Next => self.next.0 = chord,
            HotkeyAction::Previous => self.previous.0 = chord,
            HotkeyAction::Back => self.back.0 = chord,
            HotkeyAction::Stay => self.stay.0 = chord,
            HotkeyAction::Clipboard => self.clipboard.0 = chord,
        }
    }

    /// Make loaded settings well formed: nine jump slots, only usable combinations, and no
    /// combination on two actions (the first in [`HotkeyAction::all`] keeps it).
    pub fn tidy(mut self) -> Self {
        self.jump.resize(JUMP_SLOTS, Slot(None));
        let mut seen = BTreeSet::new();
        for action in HotkeyAction::all() {
            if let Some(chord) = self.get(action) {
                if chord.check().is_err() || !seen.insert(chord) {
                    self.put(action, None);
                }
            }
        }
        self
    }

    /// Give `action` a new combination, or none. Refused when the combination cannot be a
    /// hotkey or another action has it; nothing changes then.
    pub fn assign(&mut self, action: HotkeyAction, chord: Option<Chord>) -> Result<(), ChordError> {
        if let Some(chord) = chord {
            chord.check()?;
            if let Some(other) = self.action_of(chord).filter(|other| *other != action) {
                return Err(ChordError::InUse(other));
            }
        }
        self.jump.resize(JUMP_SLOTS, Slot(None));
        self.put(action, chord);
        Ok(())
    }

    /// Put `action` back to its default. When another action has taken that combination in the
    /// meantime the default cannot come back and the error names that action.
    pub fn reset(&mut self, action: HotkeyAction) -> Result<(), ChordError> {
        self.assign(action, Self::default().get(action))
    }

    pub fn action_of(&self, chord: Chord) -> Option<HotkeyAction> {
        HotkeyAction::all().find(|action| self.get(*action) == Some(chord))
    }

    /// The action of the hotkey that pressing `key` completes, given the modifier keys that
    /// are down on this computer's keyboard (HID usages, left and right ones told apart).
    ///
    /// The modifiers must be exactly the hotkey's: one more and it is another combination.
    /// On Windows the right Alt key never counts. On many layouts it is AltGr, which Windows
    /// reports as Ctrl and right Alt together, and people type `@`, `€` or `{` with it.
    pub fn action_for<'a>(
        &self,
        held_modifiers: impl IntoIterator<Item = &'a u16>,
        key: u16,
        os: Os,
    ) -> Option<HotkeyAction> {
        if keymap::is_modifier(key) {
            return None;
        }
        let mut mods = 0;
        for usage in held_modifiers {
            mods |= match *usage {
                hid::KEY_LEFT_CONTROL | hid::KEY_RIGHT_CONTROL => MOD_CTRL,
                hid::KEY_LEFT_SHIFT | hid::KEY_RIGHT_SHIFT => MOD_SHIFT,
                hid::KEY_LEFT_ALT => MOD_ALT,
                hid::KEY_RIGHT_ALT if os == Os::Windows => return None,
                hid::KEY_RIGHT_ALT => MOD_ALT,
                hid::KEY_LEFT_GUI | hid::KEY_RIGHT_GUI => MOD_META,
                _ => 0,
            };
        }
        self.action_of(Chord { mods, key })
    }
}

/// The computers of a Space in the order the jump hotkeys number them: as they stand in
/// Arrange, from left to right, and from top to bottom where two start at the same place. Every
/// computer works this out from the same layout, so "computer 2" is the same one everywhere,
/// and a computer that is asleep keeps its number.
pub fn jump_order(layout: &Layout) -> Vec<HostId> {
    let mut hosts: Vec<(i32, i32, HostId)> = Vec::new();
    for p in &layout.placements {
        match hosts.iter_mut().find(|(_, _, host)| *host == p.host) {
            Some(entry) => {
                // The computer's leftmost display, and the topmost of those.
                if (p.gx, p.gy) < (entry.0, entry.1) {
                    (entry.0, entry.1) = (p.gx, p.gy);
                }
            }
            None => hosts.push((p.gx, p.gy, p.host)),
        }
    }
    hosts.sort();
    hosts.into_iter().map(|(_, _, host)| host).collect()
}

/// The numbering after the layout changed. `live` is [`jump_order`] of the layout, which holds
/// only computers that are connected. A computer that is still part of the Space but not
/// connected keeps the number it had, so that the others do not move up while it is away:
/// "computer 3" stays computer 3.
pub fn merge_jump_order(previous: &[HostId], live: &[HostId], is_member: impl Fn(HostId) -> bool) -> Vec<HostId> {
    let mut order = live.to_vec();
    for (at, host) in previous.iter().enumerate() {
        if !order.contains(host) && is_member(*host) {
            order.insert(at.min(order.len()), *host);
        }
    }
    order
}

/// Where a jump hotkey leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JumpChoice {
    To(HostId),
    /// The Space has no computer with that number.
    NoSuchComputer,
    /// That computer is asleep, locked out, disconnected or not accepting input.
    Unavailable(HostId),
    /// "Next", "previous" or "back" with no other computer to go to.
    Nowhere,
}

/// Work out the target of a jump action. `order` is [`jump_order`], `current` the computer the
/// cursor is on, `back` the one it was on before, and `available` says whether a computer can
/// take the cursor now. "Next" and "previous" skip computers that cannot.
pub fn jump_choice(
    action: HotkeyAction,
    order: &[HostId],
    current: HostId,
    back: Option<HostId>,
    available: impl Fn(HostId) -> bool,
) -> JumpChoice {
    let checked = |host: HostId| {
        if available(host) {
            JumpChoice::To(host)
        } else {
            JumpChoice::Unavailable(host)
        }
    };
    let step = |forward: bool| {
        let len = order.len();
        let Some(at) = order.iter().position(|host| *host == current) else {
            return order.iter().copied().find(|host| available(*host)).map_or(JumpChoice::Nowhere, JumpChoice::To);
        };
        (1..len)
            .map(|n| order[if forward { (at + n) % len } else { (at + len - n) % len }])
            .find(|host| available(*host))
            .map_or(JumpChoice::Nowhere, JumpChoice::To)
    };
    match action {
        HotkeyAction::Jump(n) => order.get(usize::from(n)).map_or(JumpChoice::NoSuchComputer, |host| checked(*host)),
        HotkeyAction::Next => step(true),
        HotkeyAction::Previous => step(false),
        HotkeyAction::Back => match back {
            Some(host) if host != current => checked(host),
            _ => JumpChoice::Nowhere,
        },
        HotkeyAction::Stay | HotkeyAction::Clipboard => JumpChoice::Nowhere,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seam_proto::Placement;

    const FAMILY: u8 = MOD_CTRL | MOD_ALT | MOD_SHIFT;
    const CTRL_ALT_SHIFT: [u16; 3] = [hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_LEFT_SHIFT];

    fn h(n: u128) -> HostId {
        HostId::from_u128(n)
    }

    /// `ui/hotkeys.js` builds the same strings (`hotkeyDefault`) to mark changed rows.
    #[test]
    fn the_defaults_are_the_ones_the_settings_page_knows() {
        let text = serde_json::to_value(Hotkeys::default()).unwrap();
        for n in 1..=9 {
            assert_eq!(text["jump"][n - 1], format!("Ctrl+Alt+Shift+Digit{n}"));
        }
        assert_eq!(text["next"], "Ctrl+Alt+Shift+BracketRight");
        assert_eq!(text["previous"], "Ctrl+Alt+Shift+BracketLeft");
        assert_eq!(text["back"], "Ctrl+Alt+Shift+Backquote");
        assert_eq!(text["stay"], "Ctrl+Alt+Shift+Digit0");
        assert_eq!(text["clipboard"], "Ctrl+Alt+Shift+Backslash");
    }

    #[test]
    fn a_computer_that_is_away_keeps_its_number() {
        let (a, b, c, d) = (h(1), h(2), h(3), h(4));
        let member = |_| true;
        // The middle one disconnects, comes back, and the first one disconnects.
        assert_eq!(merge_jump_order(&[a, b, c], &[a, c], member), [a, b, c]);
        assert_eq!(merge_jump_order(&[a, b, c], &[a, b, c], member), [a, b, c]);
        assert_eq!(merge_jump_order(&[a, b, c], &[b, c], member), [a, b, c]);
        // A computer that was removed from the Space gives its number up.
        assert_eq!(merge_jump_order(&[a, b, c], &[a, c], |host| host != b), [a, c]);
        // Arrange was changed while one was away: the connected ones follow Arrange.
        assert_eq!(merge_jump_order(&[a, b, c], &[c, a], member), [c, b, a]);
        // A new computer takes its place in Arrange.
        assert_eq!(merge_jump_order(&[a, b, c], &[a, d, c], member), [a, b, d, c]);
        assert_eq!(merge_jump_order(&[], &[a, b], member), [a, b]);
    }

    #[test]
    fn a_combination_is_saved_as_text_and_read_back() {
        let chord = Chord::new(FAMILY, hid::KEY_1);
        assert_eq!(chord.to_string(), "Ctrl+Alt+Shift+Digit1");
        assert_eq!("Ctrl+Alt+Shift+Digit1".parse(), Ok(chord));
        // Every key that has a name survives the round trip, with every modifier set.
        let mut keys = 0;
        for key in 0..=0xE7u16 {
            for mods in 0..=15u8 {
                let chord = Chord::new(mods, key);
                if chord.check().is_ok() {
                    assert_eq!(chord.to_string().parse(), Ok(chord), "{chord}");
                    keys += 1;
                }
            }
        }
        assert!(keys > 1000, "{keys}");
        for bad in ["", "Digit1+Ctrl", "Ctrl+Ctrl+Digit1", "Hyper+KeyA", "Ctrl+Keya", "Ctrl+Digit10", "Ctrl+F25", "Ctrl+"] {
            assert_eq!(bad.parse::<Chord>(), Err(ChordError::Unknown), "{bad:?}");
        }
    }

    #[test]
    fn a_hotkey_must_leave_typing_and_the_emergency_release_alone() {
        let check = |mods, key| Chord::new(mods, key).check();
        assert_eq!(check(0, hid::KEY_A), Err(ChordError::NeedsModifier));
        assert_eq!(check(MOD_SHIFT, hid::KEY_A), Err(ChordError::NeedsModifier));
        assert_eq!(check(0, hid::KEY_F5), Err(ChordError::NeedsModifier));
        assert_eq!(check(MOD_CTRL, hid::KEY_A), Ok(()));
        assert_eq!(check(MOD_META | MOD_SHIFT, hid::KEY_F5), Ok(()));
        // A key that types nothing may stand alone.
        assert_eq!(check(0, hid::KEY_F13), Ok(()));
        assert_eq!(check(FAMILY, hid::KEY_ESCAPE), Err(ChordError::Reserved));
        assert_eq!(check(FAMILY | MOD_META, hid::KEY_ESCAPE), Err(ChordError::Reserved));
        assert_eq!(check(MOD_CTRL | MOD_ALT, hid::KEY_ESCAPE), Ok(()));
        assert_eq!(check(MOD_CTRL | MOD_ALT, hid::KEY_DELETE), Err(ChordError::Reserved));
        assert_eq!(check(MOD_CTRL, MASK_KEY), Err(ChordError::Reserved));
        assert_eq!(check(MOD_CTRL, hid::KEY_LEFT_SHIFT), Err(ChordError::Unknown));
    }

    #[test]
    fn the_defaults_are_usable_and_no_two_are_the_same() {
        let defaults = Hotkeys::default();
        assert_eq!(defaults.clone().tidy(), defaults);
        let chords: BTreeSet<Chord> = HotkeyAction::all().filter_map(|a| defaults.get(a)).collect();
        assert_eq!(chords.len(), JUMP_SLOTS + 5);
        assert!(chords.iter().all(|c| c.mods == FAMILY && c.check().is_ok()));
        assert_eq!(defaults.get(HotkeyAction::Jump(0)), Some(Chord::new(FAMILY, hid::KEY_1)));
        assert_eq!(defaults.get(HotkeyAction::Jump(8)), Some(Chord::new(FAMILY, hid::KEY_9)));
        assert_eq!(defaults.get(HotkeyAction::Stay), Some(Chord::new(FAMILY, hid::KEY_0)));
    }

    /// Shortcut translation (`crate::shortcuts`) works on another computer and never sees a
    /// hotkey's last key. Still, no default hotkey may be a combination that its table gives a
    /// meaning to on any system: the user would lose that shortcut on the keyboard that jumps.
    #[test]
    fn no_default_is_a_shortcut_of_the_translation_table() {
        use crate::shortcuts::{lookup, Convention, Mods, RESERVED, TABLE};
        let defaults = Hotkeys::default();
        let kinds = [Convention::Mac, Convention::Windows, Convention::Linux];
        for action in HotkeyAction::all() {
            let chord = defaults.get(action).expect("a default");
            let mut mods = Mods::NONE;
            for (mine, theirs) in
                [(MOD_CTRL, Mods::CTRL), (MOD_ALT, Mods::ALT), (MOD_SHIFT, Mods::SHIFT), (MOD_META, Mods::GUI)]
            {
                if chord.mods & mine != 0 {
                    mods = Mods(mods.0 | theirs.0);
                }
            }
            for from in kinds {
                for to in kinds {
                    assert!(lookup(from, to, mods, chord.key).is_none(), "{action} is translated from {from:?} to {to:?}");
                }
                for row in TABLE {
                    for theirs in row.column(from) {
                        let same = theirs.mods == mods
                            || (row.with_shift && Mods(theirs.mods.0 | Mods::SHIFT.0) == mods);
                        assert!(!(same && theirs.key == chord.key), "{action} is \"{}\" on {from:?}", row.name);
                    }
                }
            }
            for (kind, reserved, _) in RESERVED {
                assert!(!(reserved.mods == mods && reserved.key == chord.key), "{action} is reserved on {kind:?}");
            }
        }
    }

    #[test]
    fn only_the_exact_modifiers_complete_a_hotkey() {
        let s = Hotkeys::default();
        let go = |held: &[u16], key, os| s.action_for(held, key, os);
        for os in [Os::Windows, Os::MacOs] {
            assert_eq!(go(&CTRL_ALT_SHIFT, hid::KEY_2, os), Some(HotkeyAction::Jump(1)));
            assert_eq!(go(&CTRL_ALT_SHIFT, hid::KEY_GRAVE, os), Some(HotkeyAction::Back));
            assert_eq!(go(&CTRL_ALT_SHIFT, hid::KEY_0, os), Some(HotkeyAction::Stay));
            // The right-hand Ctrl and Shift are the same modifiers.
            let right = [hid::KEY_RIGHT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_RIGHT_SHIFT];
            assert_eq!(go(&right, hid::KEY_RIGHT_BRACKET, os), Some(HotkeyAction::Next));
            // One modifier short, one too many, or no hotkey key: typing goes on.
            assert_eq!(go(&CTRL_ALT_SHIFT[..2], hid::KEY_2, os), None);
            let with_win = [CTRL_ALT_SHIFT.as_slice(), &[hid::KEY_LEFT_GUI]].concat();
            assert_eq!(go(&with_win, hid::KEY_2, os), None);
            assert_eq!(go(&CTRL_ALT_SHIFT, hid::KEY_A, os), None);
            assert_eq!(go(&CTRL_ALT_SHIFT, hid::KEY_LEFT_SHIFT, os), None);
            assert_eq!(go(&[], hid::KEY_2, os), None);
        }
        // AltGr on Windows is Ctrl plus the right Alt: it types characters and is never ours.
        let alt_gr = [hid::KEY_LEFT_CONTROL, hid::KEY_RIGHT_ALT, hid::KEY_LEFT_SHIFT];
        assert_eq!(go(&alt_gr, hid::KEY_2, Os::Windows), None);
        assert_eq!(go(&alt_gr, hid::KEY_2, Os::MacOs), Some(HotkeyAction::Jump(1)));
    }

    #[test]
    fn a_combination_belongs_to_one_action() {
        let mut s = Hotkeys::default();
        let f1 = Chord::new(MOD_CTRL | MOD_ALT, hid::KEY_F1);
        assert_eq!(s.assign(HotkeyAction::Jump(0), Some(f1)), Ok(()));
        assert_eq!(s.get(HotkeyAction::Jump(0)), Some(f1));
        // Taken: refused, and nothing changed.
        let before = s.clone();
        assert_eq!(s.assign(HotkeyAction::Next, Some(f1)), Err(ChordError::InUse(HotkeyAction::Jump(0))));
        assert_eq!(s.assign(HotkeyAction::Back, Some(Chord::new(0, hid::KEY_A))), Err(ChordError::NeedsModifier));
        assert_eq!(s, before);
        // Assigning an action the combination it already has is not a conflict.
        assert_eq!(s.assign(HotkeyAction::Jump(0), Some(f1)), Ok(()));
        // Cleared, the old default is free for something else, and then cannot be reset to.
        assert_eq!(s.assign(HotkeyAction::Stay, None), Ok(()));
        assert_eq!(s.get(HotkeyAction::Stay), None);
        let zero = Hotkeys::default().get(HotkeyAction::Stay);
        assert_eq!(s.assign(HotkeyAction::Back, zero), Ok(()));
        assert_eq!(s.reset(HotkeyAction::Stay), Err(ChordError::InUse(HotkeyAction::Back)));
        assert_eq!(s.reset(HotkeyAction::Back), Ok(()));
        assert_eq!(s.reset(HotkeyAction::Stay), Ok(()));
        assert_eq!(s.reset(HotkeyAction::Jump(0)), Ok(()));
        assert_eq!(s, Hotkeys::default());
    }

    #[test]
    fn saved_settings_keep_cleared_hotkeys_and_survive_damage() {
        // A settings file from before the feature has no entry: the defaults apply.
        let old: Hotkeys = serde_json::from_str("{}").unwrap();
        assert_eq!(old, Hotkeys::default());
        // A cleared hotkey stays cleared, a missing one is its default.
        let json = r#"{"jump":["Ctrl+Alt+F1",null],"stay":null,"back":"Ctrl+Alt+F1","next":"nonsense"}"#;
        let loaded = serde_json::from_str::<Hotkeys>(json).unwrap().tidy();
        assert_eq!(loaded.jump.len(), JUMP_SLOTS);
        assert_eq!(loaded.get(HotkeyAction::Jump(0)), Some(Chord::new(MOD_CTRL | MOD_ALT, hid::KEY_F1)));
        assert_eq!(loaded.get(HotkeyAction::Jump(1)), None);
        assert_eq!(loaded.get(HotkeyAction::Jump(2)), None);
        assert_eq!(loaded.get(HotkeyAction::Stay), None);
        // The same combination twice: the first action keeps it. Text that is no combination: none.
        assert_eq!(loaded.get(HotkeyAction::Back), None);
        assert_eq!(loaded.get(HotkeyAction::Next), None);
        assert_eq!(loaded.get(HotkeyAction::Previous), Hotkeys::default().get(HotkeyAction::Previous));
        let again: Hotkeys = serde_json::from_str(&serde_json::to_string(&loaded).unwrap()).unwrap();
        assert_eq!(again.tidy(), loaded);
        for action in HotkeyAction::all() {
            assert_eq!(action.to_string().parse(), Ok(action));
        }
    }

    fn placement(host: HostId, display_id: u32, gx: i32, gy: i32) -> Placement {
        Placement { host, display_id, gx, gy, w: 1000, h: 800 }
    }

    #[test]
    fn computers_are_numbered_as_they_stand_in_arrange() {
        let layout = Layout::new(
            1,
            h(1),
            vec![
                placement(h(7), 1, 1000, 0),
                placement(h(3), 1, 3000, 0),
                // Two displays: the leftmost one places the computer.
                placement(h(3), 2, -1000, 100),
                placement(h(9), 1, 0, 0),
                // Same column as h(9), lower down.
                placement(h(2), 1, 0, 800),
            ],
        );
        assert_eq!(jump_order(&layout), vec![h(3), h(9), h(2), h(7)]);
        assert_eq!(jump_order(&Layout::new(1, h(1), vec![])), Vec::<HostId>::new());
    }

    #[test]
    fn a_jump_names_its_computer_or_says_why_not() {
        let order = [h(1), h(2), h(3)];
        let all = |_| true;
        let choice = |action, current, back, available: &dyn Fn(HostId) -> bool| {
            jump_choice(action, &order, current, back, available)
        };
        use JumpChoice::*;
        use HotkeyAction::*;
        assert_eq!(choice(Jump(1), h(1), None, &all), To(h(2)));
        // The computer the cursor is on is a target like any other; the caller makes it a no-op.
        assert_eq!(choice(Jump(0), h(1), None, &all), To(h(1)));
        assert_eq!(choice(Jump(3), h(1), None, &all), NoSuchComputer);
        assert_eq!(choice(Jump(2), h(1), None, &|host| host != h(3)), Unavailable(h(3)));
        // Next and previous go round and skip a computer that cannot take the cursor.
        assert_eq!(choice(Next, h(1), None, &all), To(h(2)));
        assert_eq!(choice(Next, h(3), None, &all), To(h(1)));
        assert_eq!(choice(Previous, h(1), None, &all), To(h(3)));
        assert_eq!(choice(Next, h(1), None, &|host| host != h(2)), To(h(3)));
        assert_eq!(choice(Previous, h(1), None, &|host| host != h(3)), To(h(2)));
        assert_eq!(choice(Next, h(1), None, &|host| host == h(1)), Nowhere);
        assert_eq!(jump_choice(Next, &[h(1)], h(1), None, all), Nowhere);
        // A cursor on a computer that is in no layout still gets somewhere.
        assert_eq!(choice(Next, h(8), None, &all), To(h(1)));
        assert_eq!(choice(Back, h(1), Some(h(3)), &all), To(h(3)));
        assert_eq!(choice(Back, h(1), Some(h(3)), &|host| host != h(3)), Unavailable(h(3)));
        assert_eq!(choice(Back, h(1), None, &all), Nowhere);
        assert_eq!(choice(Back, h(1), Some(h(1)), &all), Nowhere);
    }
}
