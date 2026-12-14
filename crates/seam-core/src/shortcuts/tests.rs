use std::collections::BTreeSet;

use seam_proto::keymap::{hid, is_modifier, remap_modifier};
use seam_proto::ModifierLayout;

use super::*;

const LCTRL: u16 = hid::KEY_LEFT_CONTROL;
const LSHIFT: u16 = hid::KEY_LEFT_SHIFT;
const LALT: u16 = hid::KEY_LEFT_ALT;
const LGUI: u16 = hid::KEY_LEFT_GUI;
const RCTRL: u16 = hid::KEY_RIGHT_CONTROL;
const RSHIFT: u16 = hid::KEY_RIGHT_SHIFT;
const RALT: u16 = hid::KEY_RIGHT_ALT;
const RGUI: u16 = hid::KEY_RIGHT_GUI;

const C: Mods = Mods::CTRL;
const S: Mods = Mods::SHIFT;
const A: Mods = Mods::ALT;
const G: Mods = Mods::GUI;
const fn m(a: Mods, b: Mods) -> Mods {
    Mods(a.0 | b.0)
}

use Convention::{Linux, Mac, Windows};

const PAIRS: [(Convention, Convention); 4] = [(Mac, Windows), (Mac, Linux), (Windows, Mac), (Linux, Mac)];
const LAYOUTS: [ModifierLayout; 3] =
    [ModifierLayout::Positional, ModifierLayout::CtrlCmdSwap, ModifierLayout::None];

/// What the controlled computer saw happen, for the assertions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// A key that is not a modifier went down while these modifier roles were down.
    Key(Mods, u16),
    /// Modifiers went down and up again with no key in between.
    Tap(Mods),
    Action(Action),
}

/// A translator with a model of the controlled computer behind it. The model fails the test
/// the moment a key goes down twice or up without being down.
struct Sim {
    tr: Translator,
    layout: ModifierLayout,
    down: BTreeSet<u16>,
    seen: Vec<Seen>,
    log: Vec<Emit>,
    /// Modifier roles that went down since the last key or action, for telling a tap.
    fresh: u8,
    buf: Vec<Emit>,
}

impl Sim {
    fn new(from: Convention, to: Convention) -> Self {
        Self {
            tr: Translator::new(from, to),
            layout: ModifierLayout::None,
            down: BTreeSet::new(),
            seen: Vec::new(),
            log: Vec::new(),
            fresh: 0,
            buf: Vec::new(),
        }
    }

    fn mods_down(&self) -> Mods {
        Mods(roles(self.down.iter().filter(|u| is_modifier(**u)).fold(0, |bits, u| bits | bit_of(*u))))
    }

    fn apply(&mut self) {
        let emits = std::mem::take(&mut self.buf);
        for emit in &emits {
            match *emit {
                Emit::Down(usage) => {
                    assert!(self.down.insert(usage), "0x{usage:02X} went down twice: {:?}", self.log);
                    if is_modifier(usage) {
                        self.fresh |= roles(bit_of(usage));
                    } else {
                        self.seen.push(Seen::Key(self.mods_down(), usage));
                        self.fresh = 0;
                    }
                }
                Emit::Up(usage) => {
                    assert!(self.down.remove(&usage), "0x{usage:02X} went up without being down: {:?}", self.log);
                    let role = if is_modifier(usage) { roles(bit_of(usage)) } else { 0 };
                    if self.fresh & role != 0 {
                        // A modifier that saw no key while it was down.
                        if self.mods_down().0 & self.fresh == 0 {
                            self.seen.push(Seen::Tap(Mods(self.fresh)));
                            self.fresh = 0;
                        }
                    }
                }
                Emit::Repeat(usage) => {
                    assert!(self.down.contains(&usage), "0x{usage:02X} repeated without being down");
                }
                Emit::Action(action) => {
                    self.seen.push(Seen::Action(action));
                    self.fresh = 0;
                }
            }
            self.log.push(*emit);
        }
        self.buf = emits;
        self.buf.clear();
    }

    /// The wire usage the capturing computer sends for a physical key under the layout.
    fn wire(&self, physical: u16) -> u16 {
        let (from, to) = self.tr.conventions();
        remap_modifier(physical, from.wire_os(), to.wire_os(), self.layout)
    }

    fn press(&mut self, physical: u16) {
        let wire = self.wire(physical);
        self.tr.key_down(wire, self.layout, &mut self.buf);
        self.apply();
    }

    fn release(&mut self, physical: u16) {
        self.release_as(physical, true);
    }

    fn release_as(&mut self, physical: u16, by_hand: bool) {
        let wire = self.wire(physical);
        let before = self.down.clone();
        self.tr.key_up(wire, by_hand, &mut self.buf);
        self.apply();
        assert!(
            self.down.is_subset(&before),
            "a key going up left something new down: {:?} -> {:?}",
            before,
            self.down
        );
    }

    fn repeat(&mut self, physical: u16) -> Vec<Emit> {
        let wire = self.wire(physical);
        self.tr.key_repeat(wire, &mut self.buf);
        let emits = self.buf.clone();
        self.apply();
        emits
    }

    /// Press the keys in order, then let go of them in reverse order.
    fn stroke(&mut self, keys: &[u16]) {
        for key in keys {
            self.press(*key);
        }
        for key in keys.iter().rev() {
            self.release(*key);
        }
    }

    fn assert_nothing_held(&self) {
        assert!(self.down.is_empty(), "left down on the controlled computer: {:?}\n{:?}", self.down, self.log);
        assert!(self.tr.is_idle(), "the translator still holds state: {:?}", self.tr);
    }
}

/// The left-hand keys for a set of modifier roles.
fn keys_of(mods: Mods) -> Vec<u16> {
    [LCTRL, LSHIFT, LALT, LGUI].into_iter().filter(|u| mods.0 & roles(bit_of(*u)) != 0).collect()
}

/// What `to` must see for a chord by the modifier rules alone.
fn by_the_rules(from: Convention, mods: Mods, key: u16) -> Seen {
    let rule = if from.is_mac() { BASE_MAC_TO_PC } else { BASE_PC_TO_MAC };
    let image = (0..4).filter(|role| mods.0 & (1 << role) != 0).fold(0, |bits, role| bits | rule[role].0);
    Seen::Key(Mods(image), key)
}

fn expect(from: Convention, to: Convention, row: &Shortcut, chord: Chord, shifted: bool) -> Seen {
    let mods = if shifted { m(chord.mods, S) } else { chord.mods };
    let Some(target) = row.pressed_on(to) else {
        return by_the_rules(from, mods, chord.key);
    };
    if let Some((_, _, instead)) =
        RESERVED.iter().find(|(c, r, _)| *c == to && r.mods == target.mods && r.key == target.key)
    {
        return match instead {
            Some(action) => Seen::Action(*action),
            None => by_the_rules(from, mods, chord.key),
        };
    }
    let out = if shifted { m(target.mods, S) } else { target.mods };
    if target.key == TAP {
        Seen::Tap(out)
    } else {
        Seen::Key(out, target.key)
    }
}

/// Every row, every spelling, every direction, with and without Shift where the row says so:
/// the controlled computer sees exactly the row's chord, once, and nothing stays down.
#[test]
fn every_row_of_the_table_translates_as_written() {
    let mut cases = 0;
    for (from, to) in PAIRS {
        for row in TABLE {
            for chord in row.column(from).iter().filter(|c| c.dir != Dir::Out) {
                for shifted in [false, true] {
                    if shifted && !(row.with_shift && !chord.mods.has(S)) {
                        continue;
                    }
                    let want = expect(from, to, row, *chord, shifted);
                    for layout in LAYOUTS {
                        let mut sim = Sim::new(from, to);
                        sim.layout = layout;
                        let mut keys = keys_of(if shifted { m(chord.mods, S) } else { chord.mods });
                        if chord.key != TAP {
                            keys.push(chord.key);
                        }
                        sim.stroke(&keys);
                        // A tap of the source's own modifier image before the chord is not the
                        // chord (Command alone is a short Ctrl on Windows).
                        let seen: Vec<Seen> = sim
                            .seen
                            .iter()
                            .copied()
                            .filter(|s| matches!(want, Seen::Tap(_)) || !matches!(s, Seen::Tap(_)))
                            .collect();
                        assert!(
                            seen.last() == Some(&want) && seen.iter().filter(|s| **s == want).count() == 1,
                            "{} ({from:?} -> {to:?}, {layout:?}, shift {shifted}): wanted {want:?}, saw {:?}\n{:?}",
                            row.id,
                            sim.seen,
                            sim.log
                        );
                        if !matches!(want, Seen::Tap(_)) {
                            assert_eq!(seen.len(), 1, "{}: more than the chord: {:?}", row.id, sim.seen);
                            // On a PC a lone Alt opens the menu bar and a lone Windows key the
                            // Start menu: no chord may leave one behind.
                            assert!(
                                to.is_mac() || !sim.seen.iter().any(|s| matches!(s, Seen::Tap(t) if t.0 & (A.0 | G.0) != 0)),
                                "{} ({from:?} -> {to:?}): a lone Alt or Windows key: {:?}\n{:?}",
                                row.id,
                                sim.seen,
                                sim.log
                            );
                        }
                        sim.assert_nothing_held();
                        cases += 1;
                    }
                }
            }
        }
    }
    println!("table rows checked: {} rows, {cases} cases", TABLE.len());
    assert!(cases > 600, "the table lost rows: {cases}");
}

/// A chord of one keyboard must mean one thing.
#[test]
fn no_chord_is_recognised_by_two_rows() {
    for convention in [Mac, Windows, Linux] {
        let mut seen: Vec<(u8, u16, &str)> = Vec::new();
        for row in TABLE {
            for chord in row.column(convention).iter().filter(|c| c.dir != Dir::Out) {
                let mut spellings = vec![chord.mods.0];
                if row.with_shift && !chord.mods.has(S) {
                    spellings.push(chord.mods.0 | S.0);
                }
                for mods in spellings {
                    if let Some(other) = seen.iter().find(|(m, k, _)| *m == mods && *k == chord.key) {
                        panic!("{convention:?}: {} and {} both claim mods {mods:#x} key {:#x}", other.2, row.id, chord.key);
                    }
                    seen.push((mods, chord.key, row.id));
                }
            }
        }
    }
}

#[test]
fn rows_are_well_formed() {
    let mut ids = BTreeSet::new();
    for row in TABLE {
        assert!(ids.insert(row.id), "duplicate id {}", row.id);
        assert!(!row.name.is_empty());
        for source in row.sources.split_whitespace() {
            assert!(SOURCES.iter().any(|(id, _)| *id == source), "{}: unknown source {source}", row.id);
        }
        if row.sources.is_empty() {
            assert!(row.note.contains("No primary source"), "{} cites nothing and does not say so", row.id);
        }
        for convention in [Mac, Windows, Linux] {
            for chord in row.column(convention) {
                assert!(!is_modifier(chord.key), "{}: a modifier as the key", row.id);
                if chord.key == TAP {
                    // A tap is one modifier alone, and the Windows key is the only one whose
                    // tap means something.
                    assert_eq!(chord.mods, G, "{}", row.id);
                    assert!(!convention.is_mac(), "{}", row.id);
                }
            }
        }
        // A held row keeps the source's modifier down on the target, so it needs one.
        if row.hold {
            assert!(row.mac.iter().all(|c| c.mods.0 != 0), "{}", row.id);
        }
    }
    // Every reserved chord names a system and is never the output of a lookup as keys.
    for (from, to) in PAIRS {
        for row in TABLE {
            for chord in row.column(from).iter().filter(|c| c.dir != Dir::Out) {
                if let Some(Hit { output: Output::Chord { mods, key }, .. }) = lookup(from, to, chord.mods, chord.key) {
                    assert!(
                        !RESERVED.iter().any(|(c, r, _)| *c == to && r.mods == mods && r.key == key),
                        "{} would press a reserved chord",
                        row.id
                    );
                }
            }
        }
    }
}

/// The table again, written out by hand in plain keys, so that a slip in the table or in the
/// code that reads it cannot hide behind the other.
#[test]
fn the_shortcuts_people_use_most_come_out_right() {
    use hid::*;
    let key = |mods: Mods, key: u16| Seen::Key(mods, key);
    let cases: &[(Convention, Convention, &[u16], Seen)] = &[
        // A Mac keyboard on Windows.
        (Mac, Windows, &[LGUI, KEY_C], key(C, KEY_C)),
        (Mac, Windows, &[LGUI, KEY_X], key(C, KEY_X)),
        (Mac, Windows, &[LGUI, KEY_V], key(C, KEY_V)),
        (Mac, Windows, &[RGUI, KEY_V], key(C, KEY_V)),
        (Mac, Windows, &[LGUI, LSHIFT, LALT, KEY_V], key(m(C, S), KEY_V)),
        (Mac, Windows, &[LGUI, KEY_Z], key(C, KEY_Z)),
        (Mac, Windows, &[LGUI, LSHIFT, KEY_Z], key(C, KEY_Y)),
        (Mac, Windows, &[LGUI, KEY_A], key(C, KEY_A)),
        (Mac, Windows, &[LGUI, KEY_S], key(C, KEY_S)),
        (Mac, Windows, &[LGUI, KEY_F], key(C, KEY_F)),
        (Mac, Windows, &[LGUI, KEY_W], key(C, KEY_W)),
        (Mac, Windows, &[LGUI, KEY_T], key(C, KEY_T)),
        (Mac, Windows, &[LGUI, LSHIFT, KEY_T], key(m(C, S), KEY_T)),
        (Mac, Windows, &[LGUI, KEY_Q], key(A, KEY_F4)),
        (Mac, Windows, &[LGUI, KEY_R], key(C, KEY_R)),
        (Mac, Windows, &[LGUI, KEY_L], key(C, KEY_L)),
        (Mac, Windows, &[LGUI, KEY_EQUAL], key(C, KEY_EQUAL)),
        (Mac, Windows, &[LALT, KEY_LEFT_ARROW], key(C, KEY_LEFT_ARROW)),
        (Mac, Windows, &[RALT, KEY_RIGHT_ARROW], key(C, KEY_RIGHT_ARROW)),
        (Mac, Windows, &[LALT, LSHIFT, KEY_RIGHT_ARROW], key(m(C, S), KEY_RIGHT_ARROW)),
        (Mac, Windows, &[LGUI, KEY_LEFT_ARROW], key(Mods::NONE, KEY_HOME)),
        (Mac, Windows, &[LGUI, KEY_RIGHT_ARROW], key(Mods::NONE, KEY_END)),
        (Mac, Windows, &[LGUI, LSHIFT, KEY_LEFT_ARROW], key(S, KEY_HOME)),
        (Mac, Windows, &[LGUI, KEY_UP_ARROW], key(C, KEY_HOME)),
        (Mac, Windows, &[LGUI, LSHIFT, KEY_DOWN_ARROW], key(m(C, S), KEY_END)),
        (Mac, Windows, &[LALT, KEY_BACKSPACE], key(C, KEY_BACKSPACE)),
        (Mac, Windows, &[LGUI, KEY_TAB], key(A, KEY_TAB)),
        (Mac, Windows, &[LGUI, LSHIFT, KEY_TAB], key(m(A, S), KEY_TAB)),
        (Mac, Windows, &[LGUI, LALT, KEY_ESCAPE], key(m(C, S), KEY_ESCAPE)),
        (Mac, Windows, &[LCTRL, LGUI, KEY_Q], Seen::Action(Action::Lock)),
        (Mac, Windows, &[LGUI, LSHIFT, KEY_3], key(G, KEY_PRINT_SCREEN)),
        (Mac, Windows, &[LGUI, LSHIFT, KEY_4], key(m(G, S), KEY_S)),
        (Mac, Windows, &[LGUI, LSHIFT, KEY_5], key(Mods::NONE, KEY_PRINT_SCREEN)),
        (Mac, Windows, &[LCTRL, LGUI, KEY_SPACE], key(G, KEY_PERIOD)),
        (Mac, Windows, &[LGUI, KEY_M], key(G, KEY_DOWN_ARROW)),
        (Mac, Windows, &[LCTRL, LGUI, KEY_F], key(Mods::NONE, KEY_F11)),
        (Mac, Windows, &[LCTRL, KEY_UP_ARROW], key(G, KEY_TAB)),
        // Not in the table: the modifier rules alone.
        (Mac, Windows, &[LGUI, KEY_K], key(C, KEY_K)),
        (Mac, Windows, &[LGUI, KEY_1], key(C, KEY_1)),
        (Mac, Windows, &[LGUI, LSHIFT, KEY_P], key(m(C, S), KEY_P)),
        (Mac, Windows, &[LCTRL, KEY_C], key(C, KEY_C)),
        (Mac, Windows, &[LALT, KEY_F], key(A, KEY_F)),
        (Mac, Windows, &[LGUI, KEY_BACKSPACE], key(C, KEY_BACKSPACE)),
        (Mac, Windows, &[LGUI, KEY_GRAVE], key(C, KEY_GRAVE)),
        // A PC keyboard on a Mac.
        (Windows, Mac, &[LCTRL, KEY_C], key(G, KEY_C)),
        (Windows, Mac, &[RCTRL, KEY_V], key(G, KEY_V)),
        (Windows, Mac, &[LCTRL, KEY_INSERT], key(G, KEY_C)),
        (Windows, Mac, &[LSHIFT, KEY_INSERT], key(G, KEY_V)),
        (Windows, Mac, &[LCTRL, LSHIFT, KEY_V], key(m(m(A, S), G), KEY_V)),
        (Windows, Mac, &[LCTRL, KEY_Y], key(m(G, S), KEY_Z)),
        (Windows, Mac, &[LCTRL, LSHIFT, KEY_Z], key(m(G, S), KEY_Z)),
        (Windows, Mac, &[LALT, KEY_F4], key(G, KEY_Q)),
        (Windows, Mac, &[LCTRL, KEY_F4], key(G, KEY_W)),
        (Windows, Mac, &[LCTRL, KEY_F5], key(m(G, S), KEY_R)),
        (Windows, Mac, &[LALT, KEY_D], key(G, KEY_L)),
        (Windows, Mac, &[LALT, KEY_LEFT_ARROW], key(G, KEY_LEFT_BRACKET)),
        (Windows, Mac, &[LCTRL, KEY_TAB], key(C, KEY_TAB)),
        (Windows, Mac, &[LCTRL, LSHIFT, KEY_TAB], key(m(C, S), KEY_TAB)),
        (Windows, Mac, &[LCTRL, KEY_LEFT_ARROW], key(A, KEY_LEFT_ARROW)),
        (Windows, Mac, &[LCTRL, LSHIFT, KEY_LEFT_ARROW], key(m(A, S), KEY_LEFT_ARROW)),
        (Windows, Mac, &[KEY_HOME], key(G, KEY_LEFT_ARROW)),
        (Windows, Mac, &[KEY_END], key(G, KEY_RIGHT_ARROW)),
        (Windows, Mac, &[LSHIFT, KEY_END], key(m(G, S), KEY_RIGHT_ARROW)),
        (Windows, Mac, &[LCTRL, KEY_HOME], key(G, KEY_UP_ARROW)),
        (Windows, Mac, &[LCTRL, LSHIFT, KEY_END], key(m(G, S), KEY_DOWN_ARROW)),
        (Windows, Mac, &[LCTRL, KEY_BACKSPACE], key(A, KEY_BACKSPACE)),
        (Windows, Mac, &[LCTRL, KEY_DELETE], key(A, KEY_DELETE)),
        (Windows, Mac, &[LALT, KEY_TAB], key(G, KEY_TAB)),
        (Windows, Mac, &[LALT, LSHIFT, KEY_TAB], key(m(G, S), KEY_TAB)),
        (Windows, Mac, &[LALT, KEY_GRAVE], key(G, KEY_GRAVE)),
        (Windows, Mac, &[LCTRL, LSHIFT, KEY_ESCAPE], key(m(A, G), KEY_ESCAPE)),
        (Windows, Mac, &[LGUI, KEY_L], key(m(C, G), KEY_Q)),
        (Windows, Mac, &[KEY_PRINT_SCREEN], key(m(G, S), KEY_5)),
        (Windows, Mac, &[LGUI, KEY_PRINT_SCREEN], key(m(G, S), KEY_3)),
        (Windows, Mac, &[LGUI, LSHIFT, KEY_S], key(m(G, S), KEY_4)),
        (Windows, Mac, &[LGUI, KEY_S], key(G, KEY_SPACE)),
        (Windows, Mac, &[LCTRL, KEY_ESCAPE], key(G, KEY_SPACE)),
        (Windows, Mac, &[LGUI, KEY_PERIOD], key(m(C, G), KEY_SPACE)),
        (Windows, Mac, &[LGUI, KEY_DOWN_ARROW], key(G, KEY_M)),
        (Windows, Mac, &[LGUI, KEY_D], key(Mods::NONE, KEY_F11)),
        (Windows, Mac, &[KEY_F11], key(m(C, G), KEY_F)),
        (Windows, Mac, &[LGUI, KEY_TAB], key(C, KEY_UP_ARROW)),
        (Windows, Mac, &[LCTRL, LGUI, KEY_RIGHT_ARROW], key(C, KEY_RIGHT_ARROW)),
        // Kept as they are: the Mac's Control, not Command.
        (Windows, Mac, &[LCTRL, KEY_SPACE], key(C, KEY_SPACE)),
        (Windows, Mac, &[LCTRL, KEY_GRAVE], key(C, KEY_GRAVE)),
        (Windows, Mac, &[LCTRL, KEY_Q], key(C, KEY_Q)),
        (Windows, Mac, &[LCTRL, LSHIFT, KEY_Q], key(m(C, S), KEY_Q)),
        (Windows, Mac, &[LCTRL, LSHIFT, KEY_3], key(m(C, S), KEY_3)),
        // Not in the table: Ctrl is Command, the Windows key is Control, Alt is Option.
        (Windows, Mac, &[LCTRL, KEY_K], key(G, KEY_K)),
        (Windows, Mac, &[LCTRL, KEY_1], key(G, KEY_1)),
        (Windows, Mac, &[LGUI, KEY_C], key(C, KEY_C)),
        (Windows, Mac, &[LGUI, KEY_A], key(C, KEY_A)),
        (Windows, Mac, &[LALT, KEY_F], key(A, KEY_F)),
        (Windows, Mac, &[KEY_F5], key(Mods::NONE, KEY_F5)),
        (Windows, Mac, &[KEY_F3], key(Mods::NONE, KEY_F3)),
        (Windows, Mac, &[KEY_PAGE_DOWN], key(Mods::NONE, KEY_PAGE_DOWN)),
        (Windows, Mac, &[KEY_DELETE], key(Mods::NONE, KEY_DELETE)),
        // Linux differs from Windows in a few rows.
        (Linux, Mac, &[LCTRL, KEY_Q], key(G, KEY_Q)),
        (Linux, Mac, &[LALT, KEY_F4], key(G, KEY_Q)),
        (Linux, Mac, &[LGUI, KEY_TAB], key(G, KEY_TAB)),
        (Linux, Mac, &[LGUI, KEY_H], key(G, KEY_M)),
        (Linux, Mac, &[LSHIFT, KEY_PRINT_SCREEN], key(m(G, S), KEY_3)),
        (Linux, Mac, &[LCTRL, LSHIFT, KEY_Z], key(m(G, S), KEY_Z)),
        (Mac, Linux, &[LGUI, KEY_Q], key(C, KEY_Q)),
        (Mac, Linux, &[LGUI, LSHIFT, KEY_Z], key(m(C, S), KEY_Z)),
        (Mac, Linux, &[LGUI, KEY_GRAVE], key(A, KEY_GRAVE)),
        (Mac, Linux, &[LGUI, KEY_M], key(G, KEY_H)),
        (Mac, Linux, &[LCTRL, LGUI, KEY_Q], key(G, KEY_L)),
        (Mac, Linux, &[LGUI, LSHIFT, KEY_4], key(Mods::NONE, KEY_PRINT_SCREEN)),
        // No Linux shortcut with that meaning: the modifier rules.
        (Mac, Linux, &[LCTRL, LGUI, KEY_SPACE], key(C, KEY_SPACE)),
    ];
    for (from, to, keys, want) in cases {
        for layout in LAYOUTS {
            let mut sim = Sim::new(*from, *to);
            sim.layout = layout;
            sim.stroke(keys);
            let seen: Vec<Seen> = sim.seen.iter().copied().filter(|s| !matches!(s, Seen::Tap(_))).collect();
            assert_eq!(seen, vec![*want], "{from:?} -> {to:?} {keys:02X?} under {layout:?}\n{:?}", sim.log);
            sim.assert_nothing_held();
        }
    }
    println!("hand-written cases: {}", cases.len());
}

// ---- The state machine ------------------------------------------------------------------

#[test]
fn the_app_switcher_stays_open_while_the_modifier_is_held() {
    use hid::*;
    for (from, to, hand, held) in [(Mac, Windows, LGUI, LALT), (Windows, Mac, LALT, LGUI), (Linux, Mac, LALT, LGUI)] {
        let mut sim = Sim::new(from, to);
        sim.press(hand);
        sim.press(KEY_TAB);
        sim.release(KEY_TAB);
        let opened = sim.log.len();
        assert!(sim.down.contains(&held));
        // Tab again and again, Shift for the way back, arrows inside the switcher.
        for _ in 0..3 {
            sim.stroke(&[KEY_TAB]);
        }
        sim.press(LSHIFT);
        sim.stroke(&[KEY_TAB]);
        sim.release(LSHIFT);
        sim.stroke(&[KEY_TAB]);
        sim.stroke(&[KEY_LEFT_ARROW]);
        sim.stroke(&[KEY_RIGHT_ARROW]);
        sim.press(KEY_TAB);
        assert_eq!(sim.repeat(KEY_TAB), vec![Emit::Repeat(KEY_TAB)]);
        sim.release(KEY_TAB);
        // The switcher's modifier never moved in all that time.
        assert!(
            !sim.log[opened..].iter().any(|e| matches!(e, Emit::Up(u) | Emit::Down(u) if *u == held)),
            "{from:?} -> {to:?}: {:?}",
            &sim.log[opened..]
        );
        let tabs = sim.seen.iter().filter(|s| matches!(s, Seen::Key(_, KEY_TAB))).count();
        assert_eq!(tabs, 7);
        assert!(sim.seen.contains(&Seen::Key(m(Mods(roles(bit_of(held))), S), KEY_TAB)));
        sim.release(hand);
        sim.assert_nothing_held();
    }
}

#[test]
fn another_key_ends_the_app_switcher_before_it_is_pressed() {
    use hid::*;
    let mut sim = Sim::new(Windows, Mac);
    sim.press(LALT);
    sim.stroke(&[KEY_TAB]);
    sim.press(KEY_Q);
    // Not Command+Q inside the switcher, which would quit the chosen app.
    assert_eq!(sim.seen.last(), Some(&Seen::Key(A, KEY_Q)));
    assert!(!sim.down.contains(&LGUI));
    sim.release(KEY_Q);
    sim.release(LALT);
    sim.assert_nothing_held();
}

#[test]
fn a_translated_chord_leaves_no_lone_alt_or_windows_key_behind() {
    use hid::*;
    // Option+Left on Windows is Ctrl+Left. Letting go must not tap Alt: that opens the menu.
    let mut sim = Sim::new(Mac, Windows);
    sim.press(LALT);
    sim.stroke(&[KEY_LEFT_ARROW]);
    // Ctrl went down before Alt went up, so Windows saw no tap of Alt.
    assert_eq!(sim.log, vec![Emit::Down(LALT), Emit::Down(LCTRL), Emit::Up(LALT), Emit::Down(KEY_LEFT_ARROW), Emit::Up(KEY_LEFT_ARROW), Emit::Up(LCTRL)]);
    assert_eq!(sim.seen, vec![Seen::Key(C, KEY_LEFT_ARROW)]);
    let after_chord = sim.log.len();
    sim.press(LSHIFT);
    // No Alt+Shift either: that switches the keyboard layout on Windows.
    assert_eq!(sim.mods_down(), S);
    sim.stroke(&[KEY_LEFT_ARROW]);
    assert_eq!(sim.seen.last(), Some(&Seen::Key(m(C, S), KEY_LEFT_ARROW)));
    sim.release(LSHIFT);
    sim.release(LALT);
    assert!(!sim.log[after_chord..].iter().any(|e| matches!(e, Emit::Down(LALT) | Emit::Down(RALT))));
    sim.assert_nothing_held();

    // Command+Space is one press of the Windows key, and nothing follows on release.
    let mut sim = Sim::new(Mac, Windows);
    sim.press(LGUI);
    sim.press(KEY_SPACE);
    assert_eq!(sim.log, vec![Emit::Down(LCTRL), Emit::Up(LCTRL), Emit::Down(LGUI), Emit::Up(LGUI)]);
    assert!(sim.repeat(KEY_SPACE).is_empty());
    sim.release(KEY_SPACE);
    sim.release(LGUI);
    assert_eq!(sim.log.len(), 4);
    sim.assert_nothing_held();
}

#[test]
fn the_windows_key_alone_opens_spotlight_and_only_when_tapped_by_hand() {
    use hid::*;
    let spotlight = Seen::Key(G, KEY_SPACE);

    let mut sim = Sim::new(Windows, Mac);
    sim.stroke(&[LGUI]);
    assert_eq!(sim.seen, vec![Seen::Tap(C), spotlight]);
    sim.assert_nothing_held();

    // With a key it is the Mac's Control.
    let mut sim = Sim::new(Windows, Mac);
    sim.stroke(&[LGUI, KEY_C]);
    assert_eq!(sim.seen, vec![Seen::Key(C, KEY_C)]);

    // With a click or the wheel it was held for that.
    let mut sim = Sim::new(Windows, Mac);
    sim.press(LGUI);
    sim.tr.pointer_used();
    sim.release(LGUI);
    assert_eq!(sim.seen, vec![Seen::Tap(C)]);

    // With another modifier it was a chord that was given up.
    let mut sim = Sim::new(Windows, Mac);
    sim.stroke(&[LGUI, LSHIFT]);
    assert!(!sim.seen.contains(&spotlight));

    // Let go of by Seam (the cursor left, the link ended): nothing may be pressed.
    let mut sim = Sim::new(Windows, Mac);
    sim.press(LGUI);
    sim.release_as(LGUI, false);
    assert_eq!(sim.seen, vec![Seen::Tap(C)]);
    sim.assert_nothing_held();

    // Other modifiers have no tap.
    for modifier in [LCTRL, LALT, LSHIFT, RCTRL] {
        let mut sim = Sim::new(Windows, Mac);
        sim.stroke(&[modifier]);
        assert!(matches!(sim.seen.as_slice(), [Seen::Tap(_)]), "{:?}", sim.seen);
    }
}

#[test]
fn modifiers_released_in_any_order_come_up_and_never_go_down() {
    use hid::*;
    // Every order of letting go of a three-key chord, for a few chords that replace modifiers.
    let chords: &[(Convention, Convention, [u16; 3])] = &[
        (Mac, Windows, [LGUI, LSHIFT, KEY_TAB]),
        (Mac, Windows, [LGUI, LALT, KEY_ESCAPE]),
        (Mac, Windows, [LGUI, LSHIFT, KEY_3]),
        (Mac, Windows, [LALT, LSHIFT, KEY_LEFT_ARROW]),
        (Windows, Mac, [LCTRL, LSHIFT, KEY_ESCAPE]),
        (Windows, Mac, [LCTRL, LSHIFT, KEY_LEFT_ARROW]),
        (Windows, Mac, [LALT, LSHIFT, KEY_TAB]),
        (Windows, Mac, [LGUI, LSHIFT, KEY_S]),
    ];
    let orders = [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];
    for (from, to, keys) in chords {
        for order in orders {
            for by_hand in [true, false] {
                let mut sim = Sim::new(*from, *to);
                for key in keys {
                    sim.press(*key);
                }
                for index in order {
                    // `release_as` fails if the release left anything new down.
                    sim.release_as(keys[index], by_hand);
                }
                sim.assert_nothing_held();
            }
        }
    }
}

#[test]
fn repeats_follow_the_translated_key_and_stop_when_the_modifiers_change() {
    use hid::*;
    let mut sim = Sim::new(Windows, Mac);
    sim.press(LCTRL);
    assert_eq!(sim.repeat(LCTRL), vec![Emit::Repeat(LGUI)]);
    sim.press(KEY_BACKSPACE);
    assert_eq!(sim.mods_down(), A);
    assert_eq!(sim.repeat(KEY_BACKSPACE), vec![Emit::Repeat(KEY_BACKSPACE)]);
    // Ctrl is Option for this chord, so its own repeat has nothing to repeat.
    assert!(sim.repeat(LCTRL).is_empty());
    sim.press(LSHIFT);
    assert!(sim.repeat(KEY_BACKSPACE).is_empty());
    sim.release(KEY_BACKSPACE);
    sim.release(LSHIFT);
    sim.release(LCTRL);
    sim.assert_nothing_held();

    // A key the translator never saw go down is repeated and released as it is.
    let mut tr = Translator::new(Windows, Mac);
    let mut out = Vec::new();
    tr.key_repeat(KEY_J, &mut out);
    tr.key_up(KEY_J, true, &mut out);
    assert_eq!(out, vec![Emit::Repeat(KEY_J), Emit::Up(KEY_J)]);
    assert!(tr.is_idle());
}

#[test]
fn two_keys_that_mean_the_same_key_hold_it_once() {
    use hid::*;
    // Home is Command+Left on the Mac; the Left key itself is pressed while Home is down.
    let mut sim = Sim::new(Windows, Mac);
    sim.press(KEY_HOME);
    assert!(sim.down.contains(&KEY_LEFT_ARROW));
    sim.press(KEY_LEFT_ARROW);
    sim.release(KEY_HOME);
    assert!(sim.down.contains(&KEY_LEFT_ARROW), "the second owner still holds it");
    sim.release(KEY_LEFT_ARROW);
    sim.assert_nothing_held();
}

#[test]
fn a_key_that_came_through_another_computer_is_taken_as_it_is() {
    use hid::*;
    let mut tr = Translator::new(Mac, Windows);
    let mut out = Vec::new();
    tr.raw_down(LGUI, &mut out);
    tr.raw_down(KEY_C, &mut out);
    tr.key_repeat(KEY_C, &mut out);
    tr.key_up(KEY_C, true, &mut out);
    tr.key_up(LGUI, true, &mut out);
    assert_eq!(
        out,
        vec![Emit::Down(LGUI), Emit::Down(KEY_C), Emit::Repeat(KEY_C), Emit::Up(KEY_C), Emit::Up(LGUI)]
    );
    assert!(tr.is_idle());
}

#[test]
fn the_space_layout_is_undone_before_translating() {
    use hid::*;
    // Under the positional layout a Mac's Command arrives on Windows as Alt.
    let mut tr = Translator::new(Mac, Windows);
    let mut out = Vec::new();
    tr.key_down(LALT, ModifierLayout::Positional, &mut out);
    tr.key_down(KEY_C, ModifierLayout::Positional, &mut out);
    assert_eq!(out, vec![Emit::Down(LCTRL), Emit::Down(KEY_C)]);
    // The layout changes while the keys are down: they still come up.
    out.clear();
    tr.key_up(KEY_C, true, &mut out);
    tr.key_up(LALT, true, &mut out);
    assert_eq!(out, vec![Emit::Up(KEY_C), Emit::Up(LCTRL)]);
    assert!(tr.is_idle());
}

#[test]
fn windows_and_linux_are_not_translated_between_each_other() {
    for convention in [Mac, Windows, Linux] {
        assert!(!convention.translates_to(convention));
    }
    assert!(!Windows.translates_to(Linux) && !Linux.translates_to(Windows));
    for (from, to) in PAIRS {
        assert!(from.translates_to(to));
    }
}

// ---- Generated sequences ----------------------------------------------------------------

/// A small deterministic generator (xorshift64*), so a failure names its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 33) as usize % n
    }
    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

/// The keys the generated hands press: every modifier and the keys the table is about.
const KEYBOARD: &[u16] = &[
    LCTRL, LSHIFT, LALT, LGUI, RCTRL, RSHIFT, RALT, RGUI, LCTRL, LSHIFT, LALT, LGUI,
    hid::KEY_C, hid::KEY_V, hid::KEY_Z, hid::KEY_Y, hid::KEY_Q, hid::KEY_L, hid::KEY_S, hid::KEY_D,
    hid::KEY_TAB, hid::KEY_GRAVE, hid::KEY_SPACE, hid::KEY_ESCAPE, hid::KEY_BACKSPACE, hid::KEY_DELETE,
    hid::KEY_LEFT_ARROW, hid::KEY_RIGHT_ARROW, hid::KEY_UP_ARROW, hid::KEY_HOME, hid::KEY_END,
    hid::KEY_3, hid::KEY_4, hid::KEY_F4, hid::KEY_F5, hid::KEY_F11, hid::KEY_PRINT_SCREEN,
    hid::KEY_INSERT, hid::KEY_PERIOD, hid::KEY_ENTER, hid::KEY_NON_US_BACKSLASH,
];

/// One generated session: `steps` random presses, releases, repeats and interruptions, then
/// everything that is still down is let go of in a random order. The model in [`Sim`] fails on
/// a key that goes down twice or up without being down, and on a release that leaves a new key
/// down. Returns the number of events the controlled computer saw.
fn generated_session(seed: u64, from: Convention, to: Convention, steps: usize) -> usize {
    let mut rng = Rng(seed | 1);
    let mut sim = Sim::new(from, to);
    // Physical keys that are down, with the layout each went down under.
    let mut hand: Vec<(u16, ModifierLayout)> = Vec::new();
    let mut raw: Vec<u16> = Vec::new();
    for _ in 0..steps {
        match rng.below(100) {
            // Press a key. The Space layout may have changed since the last one.
            0..=44 => {
                let key = rng.pick(KEYBOARD);
                if hand.iter().any(|(k, _)| *k == key) {
                    continue;
                }
                if rng.below(12) == 0 {
                    sim.layout = rng.pick(&LAYOUTS);
                }
                let wire = sim.wire(key);
                if raw.contains(&wire) || hand.iter().any(|(k, l)| remap_modifier(*k, from.wire_os(), to.wire_os(), *l) == wire) {
                    continue;
                }
                sim.press(key);
                hand.push((key, sim.layout));
            }
            // Let go of a key, by hand or because Seam says so.
            45..=79 => {
                if hand.is_empty() {
                    continue;
                }
                let (key, layout) = hand.swap_remove(rng.below(hand.len()));
                let now = std::mem::replace(&mut sim.layout, layout);
                sim.release_as(key, rng.below(4) != 0);
                sim.layout = now;
            }
            80..=87 => {
                if let Some(&(key, layout)) = hand.get(rng.below(hand.len().max(1))) {
                    let now = std::mem::replace(&mut sim.layout, layout);
                    sim.repeat(key);
                    sim.layout = now;
                }
            }
            88..=90 => sim.tr.pointer_used(),
            // A key relayed by a third computer.
            91..=93 => {
                let wire = rng.pick(KEYBOARD);
                if raw.contains(&wire) || hand.iter().any(|(k, l)| remap_modifier(*k, from.wire_os(), to.wire_os(), *l) == wire) {
                    continue;
                }
                sim.tr.raw_down(wire, &mut sim.buf);
                sim.apply();
                raw.push(wire);
            }
            94..=95 => {
                if !raw.is_empty() {
                    let wire = raw.swap_remove(rng.below(raw.len()));
                    sim.tr.key_up(wire, rng.below(2) == 0, &mut sim.buf);
                    sim.apply();
                }
            }
            // The stream went silent: the keys that repeat are let go of, modifiers stay.
            96..=97 => {
                let mut index = 0;
                while index < hand.len() {
                    if is_modifier(hand[index].0) {
                        index += 1;
                    } else {
                        let (key, layout) = hand.swap_remove(index);
                        let now = std::mem::replace(&mut sim.layout, layout);
                        sim.release_as(key, false);
                        sim.layout = now;
                    }
                }
            }
            // The link ended, the cursor jumped away, the emergency hotkey: everything goes.
            _ => {
                let before = sim.down.clone();
                sim.tr.release_all(&mut sim.buf);
                sim.apply();
                assert!(sim.down.is_subset(&before));
                sim.assert_nothing_held();
                hand.clear();
                raw.clear();
            }
        }
        // What is down on the target is exactly what the translator says it holds.
        let mut held = sim.tr.held_outputs();
        held.sort_unstable();
        assert_eq!(held, sim.down.iter().copied().collect::<Vec<_>>(), "seed {seed}");
        if hand.is_empty() && raw.is_empty() {
            assert!(sim.down.is_empty(), "seed {seed}: nothing is held by hand, yet {:?} is down\n{:?}", sim.down, sim.log);
        }
    }
    // The end: every key comes up, in any order, by hand or not.
    while !hand.is_empty() || !raw.is_empty() {
        if !raw.is_empty() && (hand.is_empty() || rng.below(3) == 0) {
            let wire = raw.swap_remove(rng.below(raw.len()));
            sim.tr.key_up(wire, rng.below(2) == 0, &mut sim.buf);
            sim.apply();
        } else {
            let (key, layout) = hand.swap_remove(rng.below(hand.len()));
            sim.layout = layout;
            sim.release_as(key, rng.below(2) == 0);
        }
    }
    assert!(sim.down.is_empty(), "seed {seed} ({from:?} -> {to:?}): left down {:?}\n{:?}", sim.down, sim.log);
    assert!(sim.tr.is_idle(), "seed {seed}: {:?}", sim.tr);
    sim.log.len()
}

/// The top risk of the feature: a modifier left down on the controlled computer. 24,000
/// generated sessions of 80 steps each, over both directions and both PC conventions.
#[test]
fn generated_sequences_never_leave_a_key_down_or_release_one_twice() {
    const SESSIONS_PER_PAIR: u64 = 6_000;
    let mut events = 0;
    for (index, (from, to)) in PAIRS.into_iter().enumerate() {
        for session in 0..SESSIONS_PER_PAIR {
            let seed = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(session + 1) ^ (index as u64) << 56;
            events += generated_session(seed, from, to, 80);
        }
    }
    println!(
        "generated sessions: {} of 80 steps, {events} events on the controlled computer",
        SESSIONS_PER_PAIR * PAIRS.len() as u64
    );
    assert!(events > 1_000_000);
}

/// Short sessions cut every chord off early, long ones pile keys up.
#[test]
fn generated_sequences_of_every_length_end_clean() {
    for steps in [1, 2, 3, 5, 8, 13, 400] {
        for (index, (from, to)) in PAIRS.into_iter().enumerate() {
            for session in 0..400u64 {
                generated_session((steps as u64) << 32 | session << 8 | index as u64, from, to, steps);
            }
        }
    }
}

/// Releases that never had a press (the key went down before the translator was there) do not
/// break the count of what is held.
#[test]
fn releases_without_a_press_pass_and_leave_nothing_behind() {
    let mut rng = Rng(7);
    for (from, to) in PAIRS {
        for _ in 0..2_000 {
            let mut tr = Translator::new(from, to);
            let mut out = Vec::new();
            let mut down: Vec<u16> = Vec::new();
            for _ in 0..30 {
                let key = rng.pick(KEYBOARD);
                if rng.below(2) == 0 && !down.contains(&key) {
                    tr.key_down(key, ModifierLayout::None, &mut out);
                    down.push(key);
                } else {
                    tr.key_up(key, rng.below(2) == 0, &mut out);
                    down.retain(|k| *k != key);
                }
            }
            for key in down {
                tr.key_up(key, false, &mut out);
            }
            assert!(tr.is_idle(), "{tr:?}");
            let mut held = BTreeSet::new();
            for emit in out {
                match emit {
                    Emit::Down(u) => assert!(held.insert(u)),
                    Emit::Up(u) => {
                        held.remove(&u);
                    }
                    _ => {}
                }
            }
            assert!(held.is_empty());
        }
    }
}

// ---- Typing -----------------------------------------------------------------------------

/// Every key that types something, on every keyboard the key tables know: ANSI, the ISO key
/// and the ISO hash key, the JIS and ABNT keys, the Korean and Japanese input-method keys,
/// the number pad.
fn typing_keys() -> Vec<u16> {
    let mut keys: Vec<u16> = (hid::KEY_A..=hid::KEY_SLASH).collect();
    keys.retain(|k| {
        !matches!(*k, hid::KEY_ESCAPE | hid::KEY_BACKSPACE | hid::KEY_TAB | hid::KEY_ENTER | hid::KEY_SPACE)
    });
    keys.extend([
        hid::KEY_NON_US_BACKSLASH,
        hid::KEY_INTERNATIONAL1,
        hid::KEY_INTERNATIONAL2,
        hid::KEY_INTERNATIONAL3,
        hid::KEY_INTERNATIONAL4,
        hid::KEY_INTERNATIONAL5,
        hid::KEY_LANG1,
        hid::KEY_LANG2,
        hid::KEY_CAPS_LOCK,
        hid::KEY_KP_COMMA,
        hid::KEY_KP_EQUAL,
    ]);
    keys.extend(hid::KEY_KP_DIVIDE..=hid::KEY_KP_DECIMAL);
    keys
}

/// Typing is never changed: a key that types, alone or with the modifiers that select a
/// character (Shift; AltGr on a PC keyboard; either Option key on a Mac keyboard), reaches the
/// controlled computer as the same key with the same modifier keys, in the same order, exactly
/// as the "Ctrl ⇄ Cmd" and "Off" layouts send it. Dead keys and input methods are sequences
/// of such keys, so they are covered by it.
#[test]
fn typing_is_never_changed() {
    let mut checked = 0;
    for (from, to) in PAIRS {
        let mut layers: Vec<Vec<u16>> = vec![vec![], vec![LSHIFT], vec![RSHIFT], vec![RALT], vec![RALT, LSHIFT], vec![RSHIFT, RALT]];
        if from.is_mac() {
            layers.extend([vec![LALT], vec![LALT, LSHIFT], vec![LALT, RALT]]);
        }
        for layer in &layers {
            for key in typing_keys() {
                let mut tr = Translator::new(from, to);
                let mut out = Vec::new();
                let mut want = Vec::new();
                for modifier in layer {
                    tr.key_down(*modifier, ModifierLayout::None, &mut out);
                    want.push(Emit::Down(*modifier));
                }
                tr.key_down(key, ModifierLayout::None, &mut out);
                tr.key_repeat(key, &mut out);
                tr.key_up(key, true, &mut out);
                want.extend([Emit::Down(key), Emit::Repeat(key), Emit::Up(key)]);
                for modifier in layer.iter().rev() {
                    tr.key_up(*modifier, true, &mut out);
                    want.push(Emit::Up(*modifier));
                }
                assert_eq!(out, want, "{from:?} -> {to:?}: layer {layer:02X?} key 0x{key:02X}");
                assert!(tr.is_idle());
                checked += 1;
            }
        }
    }
    println!("typing combinations checked: {checked}");
}

/// The same from the table's side: no row can claim a chord that types.
#[test]
fn no_row_claims_a_chord_that_types() {
    let typing = typing_keys();
    for row in TABLE {
        for convention in [Mac, Windows, Linux] {
            for chord in row.column(convention).iter().filter(|c| c.dir != Dir::Out) {
                if !typing.contains(&chord.key) {
                    continue;
                }
                // On a Mac, Shift and Option select characters. On a PC, Shift and the right
                // Alt key do; the left Alt key never types, and a chord with the right one is
                // not looked up at all (`a_pc_keyboards_altgr_is_never_part_of_a_shortcut`).
                let selects = if convention.is_mac() { S.0 | A.0 } else { S.0 };
                assert!(
                    chord.mods.0 & !selects != 0,
                    "{} claims a chord that types on a {convention:?} keyboard",
                    row.id
                );
            }
        }
    }
}

#[test]
fn a_pc_keyboards_altgr_is_never_part_of_a_shortcut() {
    use hid::*;
    // Left Alt+D is the address bar. AltGr+D types a character on several layouts.
    let mut sim = Sim::new(Windows, Mac);
    sim.stroke(&[LALT, KEY_D]);
    assert_eq!(sim.seen.last(), Some(&Seen::Key(G, KEY_L)));
    let mut sim = Sim::new(Windows, Mac);
    sim.stroke(&[RALT, KEY_D]);
    assert_eq!(sim.log, vec![Emit::Down(RALT), Emit::Down(KEY_D), Emit::Up(KEY_D), Emit::Up(RALT)]);
    // Also with Ctrl held, which is how some programs spell AltGr.
    let mut sim = Sim::new(Windows, Mac);
    sim.stroke(&[LCTRL, RALT, KEY_Q]);
    assert_eq!(sim.seen, vec![Seen::Key(m(G, A), KEY_Q)]);
    // A Mac keyboard's right Option is AltGr on Windows, and still Option for a shortcut.
    let mut sim = Sim::new(Mac, Windows);
    sim.stroke(&[RALT, KEY_Q]);
    assert_eq!(sim.log, vec![Emit::Down(RALT), Emit::Down(KEY_Q), Emit::Up(KEY_Q), Emit::Up(RALT)]);
}

// ---- The list for the app ---------------------------------------------------------------

#[test]
fn the_list_for_the_app_is_made_from_the_table() {
    let list = describe();
    let untranslated = TABLE.len() - list.shortcuts.len();
    assert_eq!(list.not_translated.len(), untranslated + NOT_TRANSLATED.len());
    assert!(list.not_translated.iter().any(|n| n.what == "Delete to the start of the line"));
    for info in &list.shortcuts {
        let row = TABLE.iter().find(|r| r.id == info.id).expect("row");
        assert_eq!(info.name, row.name);
        assert!(!info.mac.is_empty(), "{}", info.id);
        assert!(!info.windows.is_empty() || !info.linux.is_empty(), "{}", info.id);
        for chord in info.mac.iter().chain(&info.windows).chain(&info.linux) {
            assert!(!chord.is_empty() && chord.iter().all(|cap| !cap.is_empty() && !cap.starts_with("0x")), "{}: {chord:?}", info.id);
        }
    }
    let copy = list.shortcuts.iter().find(|s| s.id == "copy").unwrap();
    assert_eq!(copy.mac, vec![vec!["⌘".to_string(), "C".to_string()]]);
    assert_eq!(copy.windows[0], vec!["Ctrl".to_string(), "C".to_string()]);
    let launcher = list.shortcuts.iter().find(|s| s.id == "launcher").unwrap();
    assert_eq!(launcher.windows[0], vec!["Win".to_string()]);
    assert_eq!(launcher.linux[0], vec!["Super".to_string()]);
    let paste = list.shortcuts.iter().find(|s| s.id == "paste_plain").unwrap();
    assert_eq!(paste.mac[0].join(""), "⌥⇧⌘V");
    assert_eq!(paste.windows[0].join("+"), "Ctrl+Shift+V");
}

/// What the translator itself costs per key, for the latency section of the feature document:
/// `cargo test --release -p seam-core --lib translator_cost_per_key -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
fn translator_cost_per_key() {
    use std::time::Instant;
    let rounds = 200_000u32;
    for (name, keys) in [
        ("a letter", &[hid::KEY_A][..]),
        ("Command+C", &[LGUI, hid::KEY_C][..]),
        ("Command+Shift+Tab (row with other modifiers)", &[LGUI, LSHIFT, hid::KEY_TAB][..]),
        ("a key that is in no row (worst lookup)", &[LGUI, LALT, hid::KEY_F9][..]),
    ] {
        let mut tr = Translator::new(Mac, Windows);
        let mut out = Vec::with_capacity(16);
        let start = Instant::now();
        for _ in 0..rounds {
            for key in keys {
                out.clear();
                tr.key_down(*key, ModifierLayout::Positional, &mut out);
                std::hint::black_box(&out);
            }
            for key in keys.iter().rev() {
                out.clear();
                tr.key_up(*key, true, &mut out);
                std::hint::black_box(&out);
            }
        }
        let per_event = start.elapsed().as_nanos() as f64 / (f64::from(rounds) * keys.len() as f64 * 2.0);
        println!("{name}: {per_event:.0} ns per key event");
        assert!(tr.is_idle());
    }
}
