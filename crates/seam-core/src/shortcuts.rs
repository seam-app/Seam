//! Shortcuts that mean the same thing on a Mac and on a PC.
//!
//! A [`Translator`] sits on the computer that is being controlled, between the keys that arrive
//! from one other computer and the operating system. It is fed the keys of a keyboard that
//! follows one [`Convention`] and emits the keys the controlled computer must see for the same
//! meaning: Command+C from a Mac keyboard becomes Ctrl+C on Windows, Alt+Tab from a PC keyboard
//! becomes Command+Tab on a Mac.
//!
//! The translator is pure: no clock, no OS, no allocation after warm-up. The rules are data in
//! [`table`].
//!
//! # The guarantee
//!
//! Translating means the controlled computer holds other modifiers than the hand does. Every
//! output key is therefore pressed and released through one reference count
//! ([`Translator::press`] / [`Translator::unpress`]), and every reference has exactly one owner:
//! a physical modifier image, a held key, or a key taken as it is. From that follows, for any
//! order of events:
//! - the controlled computer never sees a key go down twice or up without having gone down;
//! - once every key that came in has gone up, nothing is held;
//! - a key going up never presses a modifier and leaves it down.

pub mod table;

#[cfg(test)]
mod tests;

use seam_proto::keymap::{hid, is_modifier, remap_modifier};
use seam_proto::{ModifierLayout, Os};
use serde::Serialize;

pub use table::{BASE_MAC_TO_PC, BASE_PC_TO_MAC, HOLD_KEYS, NOT_TRANSLATED, RESERVED, SOURCES, TABLE};

/// Whose shortcuts a keyboard, or a computer, follows.
///
/// Linux is here so that the table and the state machine need no change when the Linux port
/// arrives: it follows the PC rules with its own column for the few shortcuts that differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Convention {
    Mac,
    Windows,
    Linux,
}

impl Convention {
    /// The convention of a computer as protocol 8 names its system.
    pub const fn from_os(os: Os) -> Self {
        match os {
            Os::Windows => Self::Windows,
            Os::MacOs => Self::Mac,
        }
    }

    pub const fn is_mac(self) -> bool {
        matches!(self, Self::Mac)
    }

    /// Shortcuts are translated between a Mac and a PC, in either direction. Windows and Linux
    /// share their modifiers and almost every shortcut, so keys between them pass as they are.
    pub const fn translates_to(self, to: Self) -> bool {
        self.is_mac() != to.is_mac()
    }

    const fn wire_os(self) -> Os {
        match self {
            Self::Mac => Os::MacOs,
            Self::Windows | Self::Linux => Os::Windows,
        }
    }
}

/// A set of modifier roles in USB HID terms: bit 0 Control, 1 Shift, 2 Alt/Option, 3 GUI
/// (Command, the Windows key, Super).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mods(pub u8);

impl Mods {
    pub const NONE: Self = Self(0);
    pub const CTRL: Self = Self(1);
    pub const SHIFT: Self = Self(2);
    pub const ALT: Self = Self(4);
    pub const GUI: Self = Self(8);

    pub const fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// The key of a chord that consists of its modifiers alone, pressed and released.
pub const TAP: u16 = 0;

/// Whether a chord of a table column is recognised from that system's keyboard, pressed on
/// that system, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Both,
    In,
    Out,
}

/// Modifiers and one key, in the key names of one system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chord {
    pub mods: Mods,
    pub key: u16,
    pub dir: Dir,
}

/// The sections of the list in the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Group {
    Editing,
    Tabs,
    Text,
    System,
    Kept,
}

/// One meaning and the way each system spells it. See [`table`] for how to read a row.
#[derive(Debug, Clone, Copy)]
pub struct Shortcut {
    pub id: &'static str,
    pub group: Group,
    pub name: &'static str,
    pub mac: &'static [Chord],
    pub windows: &'static [Chord],
    pub linux: &'static [Chord],
    /// The row also holds with Shift added on both sides.
    pub with_shift: bool,
    /// The target's modifiers stay down while the source's are held (the app switcher).
    pub hold: bool,
    pub note: &'static str,
    /// Keys into [`SOURCES`], separated by spaces.
    pub sources: &'static str,
}

impl Shortcut {
    pub const fn column(&self, convention: Convention) -> &'static [Chord] {
        match convention {
            Convention::Mac => self.mac,
            Convention::Windows => self.windows,
            Convention::Linux => self.linux,
        }
    }

    /// The chord Seam presses on `convention` for this meaning, if that system has one.
    pub fn pressed_on(&self, convention: Convention) -> Option<Chord> {
        self.column(convention).iter().copied().find(|c| c.dir != Dir::In)
    }
}

/// Something a system does that no key press can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Lock the screen through the system's own call.
    Lock,
}

/// What the controlled computer gets for a recognised chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    Chord { mods: Mods, key: u16 },
    Action(Action),
}

/// A recognised chord and its translation.
#[derive(Debug, Clone, Copy)]
pub struct Hit {
    pub row: &'static Shortcut,
    pub output: Output,
}

/// Look `mods` + `key`, pressed on a keyboard of `from`, up in the table and say what `to`
/// must see. `None` when the chord has no row, or `to` has no shortcut with that meaning: the
/// keys then follow the modifier rules alone.
pub fn lookup(from: Convention, to: Convention, mods: Mods, key: u16) -> Option<Hit> {
    for row in TABLE {
        for chord in row.column(from) {
            if chord.dir == Dir::Out || chord.key != key {
                continue;
            }
            let shifted = if chord.mods == mods {
                false
            } else if row.with_shift
                && mods.has(Mods::SHIFT)
                && !chord.mods.has(Mods::SHIFT)
                && chord.mods.0 == mods.0 & !Mods::SHIFT.0
            {
                true
            } else {
                continue;
            };
            let target = row.pressed_on(to)?;
            if let Some((_, _, instead)) = RESERVED
                .iter()
                .find(|(conv, reserved, _)| *conv == to && reserved.mods == target.mods && reserved.key == target.key)
            {
                return instead.map(|action| Hit { row, output: Output::Action(action) });
            }
            let mods = if shifted { Mods(target.mods.0 | Mods::SHIFT.0) } else { target.mods };
            return Some(Hit { row, output: Output::Chord { mods, key: target.key } });
        }
    }
    None
}

/// One thing for the controlled computer to do, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emit {
    Down(u16),
    Up(u16),
    Repeat(u16),
    Action(Action),
}

const RIGHT_ALT: u8 = 1 << 6;

#[inline]
const fn bit_of(usage: u16) -> u8 {
    1 << (usage - hid::KEY_LEFT_CONTROL)
}

#[inline]
const fn usage_of(index: u32) -> u16 {
    hid::KEY_LEFT_CONTROL + index as u16
}

/// The roles in an eight-bit set of left and right modifier keys.
#[inline]
const fn roles(bits: u8) -> u8 {
    (bits | bits >> 4) & 0x0F
}

/// Both keys of every role in `roles`.
#[inline]
const fn both_sides(roles: u8) -> u8 {
    roles | roles << 4
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Over {
    /// The target holds the image of the physical modifiers, or less.
    None,
    /// A row put other modifiers down than the modifier rules would.
    Row,
    /// The same for a row that is held open (the app switcher).
    Hold,
}

#[derive(Debug, Clone, Copy)]
struct Held {
    wire: u16,
    /// The key that is down on the target for it; [`TAP`] when there is none.
    out: u16,
    /// The target's modifiers when it went down. Its repeats pass only while they are the same.
    mods: u8,
    /// Taken as it came, outside the translation.
    raw: bool,
}

/// The keys of one other computer's keyboard, translated for this one.
#[derive(Debug, Clone)]
pub struct Translator {
    from: Convention,
    to: Convention,
    /// The wire usage each physical modifier arrived as, by physical bit; 0 while it is up.
    wire_of: [u16; 8],
    /// Physical modifiers that are down.
    phys: u8,
    /// Target modifiers this translator holds down for them.
    out: u8,
    over: Over,
    /// The physical modifier that went down alone and has seen nothing since.
    tap: u8,
    keys: Vec<Held>,
    /// How many owners hold each output key down.
    pressed: Vec<(u16, u8)>,
}

impl Translator {
    pub fn new(from: Convention, to: Convention) -> Self {
        Self {
            from,
            to,
            wire_of: [0; 8],
            phys: 0,
            out: 0,
            over: Over::None,
            tap: 0,
            keys: Vec::with_capacity(8),
            pressed: Vec::with_capacity(12),
        }
    }

    pub fn conventions(&self) -> (Convention, Convention) {
        (self.from, self.to)
    }

    /// Nothing is down on either side.
    pub fn is_idle(&self) -> bool {
        self.phys == 0 && self.keys.is_empty() && self.pressed.is_empty()
    }

    /// The output keys that are down, for tests and assertions.
    pub fn held_outputs(&self) -> Vec<u16> {
        self.pressed.iter().map(|(usage, _)| *usage).collect()
    }

    /// Whether the key that arrived as `wire` is down as far as this translator knows.
    pub fn holds_input(&self, wire: u16) -> bool {
        wire != 0 && (self.wire_of.contains(&wire) || self.keys.iter().any(|h| h.wire == wire))
    }

    fn press(&mut self, usage: u16, out: &mut Vec<Emit>) {
        if let Some(entry) = self.pressed.iter_mut().find(|(u, _)| *u == usage) {
            entry.1 = entry.1.saturating_add(1);
        } else {
            self.pressed.push((usage, 1));
            out.push(Emit::Down(usage));
        }
    }

    fn unpress(&mut self, usage: u16, out: &mut Vec<Emit>) {
        let Some(at) = self.pressed.iter().position(|(u, _)| *u == usage) else {
            return;
        };
        self.pressed[at].1 -= 1;
        if self.pressed[at].1 == 0 {
            self.pressed.swap_remove(at);
            out.push(Emit::Up(usage));
        }
    }

    /// Make the target's modifiers `want`: releases first, then presses.
    ///
    /// One exception. On a PC, Alt or the Windows key going up right after it went down opens
    /// the menu bar or the Start menu. When such a key is being replaced, the replacement goes
    /// down first, so the system sees a chord that was given up and not a tap.
    fn set_out(&mut self, want: u8, out: &mut Vec<Emit>) {
        const TAP_MEANS_SOMETHING: u8 = both_sides(Mods::ALT.0 | Mods::GUI.0);
        let up = self.out & !want;
        let down = want & !self.out;
        let masked = !self.to.is_mac() && up & TAP_MEANS_SOMETHING != 0 && down != 0;
        if masked {
            self.press_bits(down, out);
        }
        let mut rest = up;
        while rest != 0 {
            let index = rest.trailing_zeros();
            rest &= rest - 1;
            self.unpress(usage_of(index), out);
        }
        if !masked {
            self.press_bits(down, out);
        }
        self.out = want;
    }

    fn press_bits(&mut self, mut bits: u8, out: &mut Vec<Emit>) {
        while bits != 0 {
            let index = bits.trailing_zeros();
            bits &= bits - 1;
            self.press(usage_of(index), out);
        }
    }

    /// The target key one physical modifier holds down by the modifier rules, same side.
    fn base_bit(&self, bit: u8) -> u8 {
        let index = bit.trailing_zeros();
        let rule = if self.from.is_mac() { &BASE_MAC_TO_PC } else { &BASE_PC_TO_MAC };
        let role = rule[(index % 4) as usize].0;
        if index >= 4 {
            role << 4
        } else {
            role
        }
    }

    /// What the physical modifiers `phys` hold down on the target by the modifier rules.
    fn image(&self, phys: u8) -> u8 {
        let mut rest = phys;
        let mut image = 0;
        while rest != 0 {
            let bit = rest.isolate_lowest_one();
            rest &= rest - 1;
            image |= self.base_bit(bit);
        }
        image
    }

    /// The keys to hold for a row's modifier roles: what is already down for a role stays,
    /// otherwise the side the hand holds, otherwise the left key.
    fn keys_for_roles(&self, want: u8) -> u8 {
        let image = self.image(self.phys);
        let mut bits = 0;
        for role in [1u8, 2, 4, 8] {
            if want & role == 0 {
                continue;
            }
            let sides = both_sides(role);
            bits |= if self.out & sides != 0 {
                self.out & sides
            } else if image & sides != 0 {
                image & sides
            } else {
                role
            };
        }
        bits
    }

    /// The physical usage a wire usage stands for. The computer that captured the key applied
    /// the Space's modifier layout to it; that is undone here (it is its own inverse).
    fn physical(&self, wire: u16, layout: ModifierLayout) -> u16 {
        remap_modifier(wire, self.to.wire_os(), self.from.wire_os(), layout)
    }

    /// A key of the other computer's keyboard went down.
    pub fn key_down(&mut self, wire: u16, layout: ModifierLayout, out: &mut Vec<Emit>) {
        if wire == 0 {
            return;
        }
        if self.wire_of.contains(&wire) || self.keys.iter().any(|h| h.wire == wire) {
            return self.key_repeat(wire, out);
        }
        if is_modifier(wire) {
            let bit = bit_of(self.physical(wire, layout));
            if self.phys & bit != 0 {
                // Two wire usages for one physical key: the layout changed under a held key.
                return self.raw_down(wire, out);
            }
            self.modifier_down(wire, bit, out);
        } else {
            self.plain_down(wire, out);
        }
    }

    /// A key that reached this computer through another one. The computer that captured it
    /// mapped it for the one in between, so it is taken as it is.
    pub fn raw_down(&mut self, wire: u16, out: &mut Vec<Emit>) {
        if wire == 0 {
            return;
        }
        if self.wire_of.contains(&wire) || self.keys.iter().any(|h| h.wire == wire) {
            return self.key_repeat(wire, out);
        }
        self.tap = 0;
        self.press(wire, out);
        self.keys.push(Held { wire, out: wire, mods: 0, raw: true });
    }

    fn modifier_down(&mut self, wire: u16, bit: u8, out: &mut Vec<Emit>) {
        self.tap = if self.phys == 0 && self.keys.is_empty() { bit } else { 0 };
        self.phys |= bit;
        self.wire_of[bit.trailing_zeros() as usize] = wire;
        // Also while a row's modifiers are down: the new one joins them.
        let want = self.out | self.base_bit(bit);
        self.set_out(want, out);
    }

    fn plain_down(&mut self, key: u16, out: &mut Vec<Emit>) {
        self.tap = 0;
        // AltGr types characters on a PC keyboard: such a chord is never a shortcut.
        let altgr = !self.from.is_mac() && self.phys & RIGHT_ALT != 0;
        let hit = if altgr { None } else { lookup(self.from, self.to, Mods(roles(self.phys)), key) };

        if self.over == Over::Hold && !hit.is_some_and(|h| h.row.hold) && HOLD_KEYS.contains(&key) {
            // Inside the open app switcher: the key acts there, with the switcher's modifier.
            self.press(key, out);
            self.keys.push(Held { wire: key, out: key, mods: self.out, raw: false });
            return;
        }

        let image = self.image(self.phys);
        let pressed = match hit {
            None => {
                self.set_out(image, out);
                self.over = Over::None;
                self.press(key, out);
                key
            }
            Some(Hit { output: Output::Action(action), .. }) => {
                self.set_out(0, out);
                out.push(Emit::Action(action));
                self.over = if image == 0 { Over::None } else { Over::Row };
                TAP
            }
            Some(Hit { row, output: Output::Chord { mods, key: target } }) => {
                let want = self.keys_for_roles(mods.0);
                self.set_out(want, out);
                if target == TAP {
                    self.set_out(0, out);
                } else {
                    self.press(target, out);
                }
                self.over = if self.out == image {
                    Over::None
                } else if row.hold {
                    Over::Hold
                } else {
                    Over::Row
                };
                target
            }
        };
        self.keys.push(Held { wire: key, out: pressed, mods: self.out, raw: false });
    }

    /// A key of the other computer's keyboard went up. `by_hand` says that the user let go of
    /// it while this computer has the cursor; a release that Seam made up (the cursor left, the
    /// link ended, everything is being let go) must pass `false`, and then nothing is pressed.
    pub fn key_up(&mut self, wire: u16, by_hand: bool, out: &mut Vec<Emit>) {
        if let Some(index) = self.wire_of.iter().position(|w| *w == wire && wire != 0) {
            return self.modifier_up(1 << index, by_hand, out);
        }
        if let Some(at) = self.keys.iter().position(|h| h.wire == wire) {
            let held = self.keys.remove(at);
            if held.out != TAP {
                self.unpress(held.out, out);
            }
            if !held.raw && self.over != Over::Hold {
                // A row's own modifiers go with its key: they must not meet the next click, and
                // a row without modifiers on the hand's side (Home) has no other moment to end.
                let image = self.image(self.phys);
                self.set_out(self.out & image, out);
                self.over = Over::None;
            }
            return;
        }
        // Not ours: it went down before this translator saw the keyboard. Let it go as it is,
        // unless that would release a key the translator itself holds.
        if !self.pressed.iter().any(|(usage, _)| *usage == wire) {
            out.push(Emit::Up(wire));
        }
    }

    fn modifier_up(&mut self, bit: u8, by_hand: bool, out: &mut Vec<Emit>) {
        let tapped = self.tap == bit;
        self.tap = 0;
        self.phys &= !bit;
        self.wire_of[bit.trailing_zeros() as usize] = 0;

        let image = self.image(self.phys);
        let own = self.base_bit(bit);
        let mut want = self.out;
        if self.phys == 0 {
            want = 0;
            self.over = Over::None;
        } else if self.over == Over::None {
            want &= image;
        } else {
            // The key's own output goes unless another held key stands for it too.
            want &= !own | image;
            if roles(self.phys) & roles(bit) == 0 {
                let own_roles = both_sides(roles(own));
                if self.out & own_roles != 0 {
                    // Its role was passed on by the row as it is (Shift in Command+Shift+Tab):
                    // only that role goes, the row's other modifiers stay.
                    want &= !own_roles | image;
                } else {
                    // The row had replaced it (Command by Alt): the chord is over.
                    want &= image;
                    self.over = Over::None;
                }
            }
        }
        // Only releases: a key going up never presses a modifier and leaves it down.
        self.set_out(want & self.out, out);

        if tapped && by_hand && self.phys == 0 && self.keys.is_empty() {
            if let Some(Hit { output: Output::Chord { mods, key }, .. }) =
                lookup(self.from, self.to, Mods(roles(bit)), TAP)
            {
                let want = self.keys_for_roles(mods.0);
                self.set_out(want, out);
                if key != TAP {
                    self.press(key, out);
                    self.unpress(key, out);
                }
                self.set_out(0, out);
            }
        }
    }

    /// The other computer's keyboard repeats a key that is down.
    pub fn key_repeat(&mut self, wire: u16, out: &mut Vec<Emit>) {
        if let Some(index) = self.wire_of.iter().position(|w| *w == wire && wire != 0) {
            let own = self.base_bit(1 << index);
            if self.out & own != 0 {
                out.push(Emit::Repeat(usage_of(own.trailing_zeros())));
            }
            return;
        }
        match self.keys.iter().find(|h| h.wire == wire) {
            Some(held) if held.raw || (held.out != TAP && held.mods == self.out) => {
                out.push(Emit::Repeat(held.out));
            }
            Some(_) => {}
            None => out.push(Emit::Repeat(wire)),
        }
    }

    /// A button was pressed or the wheel turned on behalf of this keyboard's user: a modifier
    /// that was held for it was not a tap.
    pub fn pointer_used(&mut self) {
        self.tap = 0;
    }

    /// Let go of everything and forget everything.
    pub fn release_all(&mut self, out: &mut Vec<Emit>) {
        for held in std::mem::take(&mut self.keys) {
            if held.out != TAP {
                self.unpress(held.out, out);
            }
        }
        self.set_out(0, out);
        for (usage, _) in std::mem::take(&mut self.pressed) {
            out.push(Emit::Up(usage));
        }
        self.wire_of = [0; 8];
        self.phys = 0;
        self.over = Over::None;
        self.tap = 0;
    }
}

// ---- The list for the app ---------------------------------------------------------------

/// One row of the list in the app: a meaning and how each keyboard spells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutInfo {
    pub id: &'static str,
    pub group: Group,
    pub name: &'static str,
    /// Spellings as key labels, the one Seam presses first. Empty: that system has none.
    pub mac: Vec<Vec<String>>,
    pub windows: Vec<Vec<String>>,
    pub linux: Vec<Vec<String>>,
    pub with_shift: bool,
    pub note: &'static str,
}

/// Something Seam leaves alone, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotTranslated {
    pub what: String,
    pub why: &'static str,
}

/// Everything the app shows under "See the shortcuts", made from the table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutList {
    pub shortcuts: Vec<ShortcutInfo>,
    pub not_translated: Vec<NotTranslated>,
}

/// The table as the app shows it.
pub fn describe() -> ShortcutList {
    let labels = |row: &Shortcut, convention: Convention| -> Vec<Vec<String>> {
        let column = row.column(convention);
        let mut chords: Vec<&Chord> = column.iter().filter(|c| c.dir != Dir::In).collect();
        chords.extend(column.iter().filter(|c| c.dir == Dir::In));
        chords.into_iter().map(|c| chord_labels(*c, convention)).collect()
    };
    let mut shortcuts = Vec::new();
    let mut not_translated = Vec::new();
    for row in TABLE {
        let pcs = [Convention::Windows, Convention::Linux];
        let heard = |c: Convention| row.column(c).iter().any(|chord| chord.dir != Dir::Out);
        let pressed = |c: Convention| row.pressed_on(c).is_some();
        let to_pc = heard(Convention::Mac) && pcs.into_iter().any(pressed);
        let to_mac = pressed(Convention::Mac) && pcs.into_iter().any(heard);
        if !to_pc && !to_mac {
            not_translated.push(NotTranslated { what: row.name.to_string(), why: row.note });
            continue;
        }
        shortcuts.push(ShortcutInfo {
            id: row.id,
            group: row.group,
            name: row.name,
            mac: labels(row, Convention::Mac),
            windows: labels(row, Convention::Windows),
            linux: labels(row, Convention::Linux),
            with_shift: row.with_shift,
            note: row.note,
        });
    }
    not_translated
        .extend(NOT_TRANSLATED.iter().map(|(what, why)| NotTranslated { what: what.to_string(), why }));
    ShortcutList { shortcuts, not_translated }
}

/// The key caps of a chord as that system prints them, modifiers first.
pub fn chord_labels(chord: Chord, convention: Convention) -> Vec<String> {
    let names: [&str; 4] = match convention {
        Convention::Mac => ["⌃", "⇧", "⌥", "⌘"],
        Convention::Windows => ["Ctrl", "Shift", "Alt", "Win"],
        Convention::Linux => ["Ctrl", "Shift", "Alt", "Super"],
    };
    // The order each system writes them in.
    let order: [usize; 4] = if convention.is_mac() { [0, 2, 1, 3] } else { [3, 0, 2, 1] };
    let mut caps: Vec<String> = order
        .into_iter()
        .filter(|&role| chord.mods.0 & (1 << role) != 0)
        .map(|role| names[role].to_string())
        .collect();
    if chord.key != TAP {
        caps.push(key_label(chord.key, convention));
    }
    caps
}

fn key_label(key: u16, convention: Convention) -> String {
    let mac = convention.is_mac();
    let fixed = match key {
        hid::KEY_ENTER => if mac { "Return" } else { "Enter" },
        hid::KEY_ESCAPE => "Esc",
        hid::KEY_BACKSPACE => if mac { "Delete" } else { "Backspace" },
        hid::KEY_TAB => "Tab",
        hid::KEY_SPACE => "Space",
        hid::KEY_MINUS => "−",
        hid::KEY_EQUAL => "+",
        hid::KEY_LEFT_BRACKET => "[",
        hid::KEY_RIGHT_BRACKET => "]",
        hid::KEY_SEMICOLON => ";",
        hid::KEY_GRAVE => "`",
        hid::KEY_COMMA => ",",
        hid::KEY_PERIOD => ".",
        hid::KEY_PRINT_SCREEN => "PrtSc",
        hid::KEY_INSERT => "Insert",
        hid::KEY_HOME => "Home",
        hid::KEY_PAGE_UP => "Page Up",
        hid::KEY_DELETE => if mac { "Fwd Delete" } else { "Delete" },
        hid::KEY_END => "End",
        hid::KEY_PAGE_DOWN => "Page Down",
        hid::KEY_RIGHT_ARROW => "→",
        hid::KEY_LEFT_ARROW => "←",
        hid::KEY_DOWN_ARROW => "↓",
        hid::KEY_UP_ARROW => "↑",
        _ => "",
    };
    if !fixed.is_empty() {
        return fixed.to_string();
    }
    match key {
        hid::KEY_A..=hid::KEY_Z => char::from(b'A' + (key - hid::KEY_A) as u8).to_string(),
        hid::KEY_1..=hid::KEY_9 => char::from(b'1' + (key - hid::KEY_1) as u8).to_string(),
        hid::KEY_0 => "0".to_string(),
        hid::KEY_F1..=hid::KEY_F12 => format!("F{}", key - hid::KEY_F1 + 1),
        other => format!("0x{other:02X}"),
    }
}
