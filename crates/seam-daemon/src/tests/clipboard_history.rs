//! Clipboard history on three real engines over loopback, with mock clipboards, keyboards and
//! displays. The rules of the list are tested in `seam_clipboard::history`, the manager in
//! `clipboard::history`; here it is the whole path: a copy on one computer, the cursor moving,
//! the list on the other, and putting an item back.
//!
//! Simulated: no real clipboard, keyboard or cursor is touched.

use std::collections::HashSet;

use seam_clipboard::ClipboardContent;

use super::jump_stay::Trio;
use super::*;
use crate::types::ClipboardHistoryItem;

const WAIT: Duration = Duration::from_secs(20);

fn text(plain: &str) -> ClipboardContent {
    ClipboardContent::Text { plain: plain.into(), html: None }
}

fn switch(engine: &Engine, on: bool) {
    let mut options = engine.snapshot().options;
    options.clipboard_history = on;
    engine.set_options(options);
}

/// Three computers in one Space, all with the history on.
fn trio() -> Trio {
    let trio = Trio::new(true);
    trio.engine.iter().for_each(|engine| switch(engine, true));
    trio
}

impl Trio {
    fn copy(&self, at: usize, plain: &str) {
        self.mock[at].clipboard().set_external(text(plain));
    }

    /// Move the cursor with the jump keys of the first computer.
    fn go(&mut self, to: usize) {
        self.hotkey(0, hid::KEY_1 + to as u16);
        self.wait_active(to);
    }

    /// `"preview@name"`, newest first. This computer's own copies have no name.
    fn list(&self, at: usize) -> Vec<String> {
        let show = |item: ClipboardHistoryItem| match item.source.name {
            Some(name) => format!("{}@{name}", item.preview),
            None => item.preview,
        };
        self.engine[at].clipboard_history().into_iter().map(show).collect()
    }

    fn wait_list(&self, at: usize, expected: &[&str]) {
        assert!(wait_until(WAIT, || self.list(at) == expected), "list of {at}: {:?}", self.list(at));
    }

    fn put_back(&self, at: usize, preview: &str) {
        let items = self.engine[at].clipboard_history();
        let id = items.iter().find(|item| item.preview == preview).expect("listed").id;
        self.engine[at].restore_clipboard_item(id).unwrap();
    }

    fn holds(&self, at: usize, plain: &str) -> bool {
        self.mock[at].clipboard().current() == Some(text(plain))
    }
}

#[test]
fn off_by_default_and_the_sync_is_the_same_either_way() {
    for on in [false, true] {
        let mut t = Trio::new(true);
        assert!(t.engine.iter().all(|engine| !engine.snapshot().options.clipboard_history));
        if on {
            t.engine.iter().for_each(|engine| switch(engine, true));
        }
        t.copy(0, "one");
        t.go(1);
        assert!(wait_until(WAIT, || t.holds(1, "one")));
        t.copy(1, "two");
        t.go(2);
        assert!(wait_until(WAIT, || t.holds(2, "two")));
        t.go(0);
        assert!(wait_until(WAIT, || t.holds(0, "two")));
        // Each computer was written to exactly once, and going round again writes nothing.
        for to in [1, 2, 0] {
            t.go(to);
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!((0..3).map(|i| t.mock[i].clipboard().write_count()).collect::<Vec<_>>(), [1, 1, 1], "on: {on}");
        assert_eq!(t.list(0).len(), if on { 2 } else { 0 });
        let snapshot = serde_json::to_string(&t.engine[0].snapshot()).unwrap();
        assert!(!snapshot.contains("\"one\"") && !snapshot.contains("\"two\""), "no content in the snapshot");
    }
}

#[test]
fn an_item_from_another_computer_goes_back_to_the_clipboard_and_travels_like_a_copy() {
    let mut t = trio();
    t.copy(0, "first");
    t.go(1);
    t.wait_list(1, &["first@computer 1"]);
    t.copy(1, "second");
    t.wait_list(1, &["second", "first@computer 1"]);
    t.go(0);
    t.wait_list(0, &["second@computer 2", "first"]);

    t.put_back(0, "first");
    assert!(t.holds(0, "first"));
    t.wait_list(0, &["first", "second@computer 2"]);
    assert_eq!(t.mock[1].clipboard().write_count(), 1, "it travels with the cursor, not before");
    t.go(1);
    t.wait_list(1, &["first@computer 1", "second"]);
    assert!(t.holds(1, "first"));
    for to in [0, 1, 0, 1] {
        t.go(to);
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!([t.mock[0].clipboard().write_count(), t.mock[1].clipboard().write_count()], [2, 2], "no echo");
    t.wait_list(0, &["first", "second@computer 2"]);
}

/// Computer 2 had the item, then got something else from computer 3. Putting the item back on
/// computer 1 must bring it to computer 2 again.
#[test]
fn an_item_put_back_reaches_a_computer_that_had_it_before() {
    let mut t = trio();
    t.copy(0, "early");
    t.go(1);
    assert!(wait_until(WAIT, || t.holds(1, "early")));
    t.go(2);
    t.copy(2, "late");
    t.go(1);
    assert!(wait_until(WAIT, || t.holds(1, "late")));
    t.go(0);
    assert!(wait_until(WAIT, || t.holds(0, "late")));
    t.put_back(0, "early");
    t.go(1);
    assert!(wait_until(WAIT, || t.holds(1, "early")), "{:?}", t.list(1));
}

#[test]
fn a_private_copy_reaches_the_other_computer_and_no_list() {
    let mut t = trio();
    t.mock[1].clipboard().set_echo_on_write(true);
    t.copy(0, "ordinary");
    t.mock[0].clipboard().set_external_private(text("hunter2"));
    t.go(1);
    assert!(wait_until(WAIT, || t.holds(1, "hunter2")), "what is shared did not change");
    // The second computer's clipboard says that this is a password, as the first one's did.
    assert!(t.mock[1].clipboard().current_is_private());
    t.mock[1].clipboard().trigger_spurious_change();
    t.go(2);
    t.go(0);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(t.list(0), ["ordinary"]);
    assert!(t.list(1).is_empty() && t.list(2).is_empty());
}

/// The whole path of the mark: a password manager's copy on one computer, the cursor moving, the
/// other computers' clipboards. The history is off by default and has no say in it.
#[test]
fn a_private_copy_arrives_with_the_private_marks_and_an_ordinary_one_without() {
    for history in [false, true] {
        let mut t = Trio::new(true);
        t.engine.iter().for_each(|engine| switch(engine, history));
        t.mock[1].clipboard().set_echo_on_write(true);
        t.copy(0, "ordinary");
        t.go(1);
        assert!(wait_until(WAIT, || t.holds(1, "ordinary")));
        t.go(0);
        t.mock[0].clipboard().set_external_private(text("hunter2"));
        t.go(1);
        assert!(wait_until(WAIT, || t.holds(1, "hunter2")));
        t.go(2);
        assert!(wait_until(WAIT, || t.holds(2, "hunter2")), "the third computer gets it from where it was copied");
        t.go(0);
        std::thread::sleep(Duration::from_millis(200));

        assert_eq!(
            t.mock[1].clipboard().marked_writes(),
            [(text("ordinary"), false), (text("hunter2"), true)],
            "history {history}"
        );
        assert_eq!(t.mock[2].clipboard().marked_writes(), [(text("hunter2"), true)], "history {history}");
        assert!(t.mock[1].clipboard().current_is_private() && t.mock[2].clipboard().current_is_private());
        assert_eq!(t.mock[0].clipboard().write_count(), 0, "nothing comes back");
        if history {
            assert_eq!(t.list(0), ["ordinary"]);
            assert_eq!(t.list(1), ["ordinary@computer 1"]);
        }
        assert!(t.list(2).is_empty());
    }
}

/// The same text is copied first from an ordinary program and, after the other computer got it,
/// from a password manager. The other computer gets it again with the mark, once.
#[test]
fn a_private_mark_found_later_reaches_the_computer_that_already_has_the_copy() {
    let mut t = trio();
    t.copy(0, "hunter2");
    t.go(1);
    t.wait_list(1, &["hunter2@computer 1"]);
    assert_eq!(t.mock[1].clipboard().write_marks(), [false]);
    t.go(0);
    t.mock[0].clipboard().set_external_private(text("hunter2"));
    assert!(t.list(0).is_empty());

    t.go(1);
    assert!(wait_until(WAIT, || t.mock[1].clipboard().write_marks() == [false, true]));
    t.wait_list(1, &[]);
    assert!(t.holds(1, "hunter2") && t.mock[1].clipboard().current_is_private());
    for to in [0, 1, 2, 1, 0] {
        t.go(to);
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(t.mock[1].clipboard().write_marks(), [false, true], "not a third time");
    assert_eq!(t.mock[2].clipboard().marked_writes(), [(text("hunter2"), true)]);
    assert_eq!(t.mock[0].clipboard().write_count(), 0);
}

#[test]
fn switching_off_and_leaving_the_space_empty_the_list() {
    let mut t = trio();
    t.copy(0, "a");
    t.go(1);
    t.wait_list(1, &["a@computer 1"]);
    switch(&t.engine[0], false);
    assert!(t.list(0).is_empty());
    assert_eq!(t.list(1).len(), 1, "each computer decides for itself");
    switch(&t.engine[0], true);
    assert!(t.list(0).is_empty());
    t.engine[1].leave_space();
    assert!(t.list(1).is_empty());
    t.copy(1, "alone");
    assert!(t.list(1).is_empty());
}

#[test]
fn nothing_is_written_to_the_settings_folder() {
    let mut t = trio();
    t.copy(0, "CANARY text");
    t.go(1);
    t.wait_list(1, &["CANARY text@computer 1"]);
    t.put_back(1, "CANARY text");
    let saved = |dir: &std::path::Path| {
        std::fs::read_to_string(dir.join("config.json")).is_ok_and(|text| text.contains("\"clipboardHistory\": true"))
    };
    assert!(wait_until(WAIT, || saved(&t.dir[1])), "the option itself is saved");
    fn scan(dir: &std::path::Path) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if entry.path().is_dir() {
                scan(&entry.path());
            } else if let Ok(bytes) = std::fs::read(entry.path()) {
                assert!(!String::from_utf8_lossy(&bytes).contains("CANARY"), "{:?}", entry.path());
            }
        }
    }
    t.dir.iter().for_each(|dir| scan(dir));
}

fn asked_to_open(events: &mut tokio::sync::broadcast::Receiver<EngineEvent>, within: Duration) -> bool {
    wait_until(within, || {
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(event, EngineEvent::OpenClipboardHistory))
    })
}

#[test]
fn the_hotkey_opens_the_list_where_the_cursor_is() {
    let mut t = trio();
    let mut here = t.engine[0].subscribe();
    let mut there = t.engine[1].subscribe();
    t.hotkey(0, hid::KEY_BACKSLASH);
    assert!(asked_to_open(&mut here, WAIT));
    t.go(1);
    assert!(!asked_to_open(&mut there, Duration::from_millis(50)));
    t.hotkey(0, hid::KEY_BACKSLASH);
    assert!(asked_to_open(&mut there, WAIT));
    assert!(!asked_to_open(&mut here, Duration::from_millis(50)));
    t.go(0);
    t.assert_clean(&[hid::KEY_BACKSLASH]);
}

#[test]
fn the_hotkey_is_an_ordinary_key_while_the_history_is_off() {
    let mut t = Trio::new(true);
    let mut events = t.engine[0].subscribe();
    for modifier in [hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_LEFT_SHIFT] {
        t.key(0, modifier, true);
    }
    assert!(!t.key(0, hid::KEY_BACKSLASH, true), "the app in front gets it");
    assert!(!t.key(0, hid::KEY_BACKSLASH, false));
    for modifier in [hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_LEFT_SHIFT] {
        t.key(0, modifier, false);
    }
    assert!(!asked_to_open(&mut events, Duration::from_millis(50)));

    // Changing another hotkey meanwhile does not switch this one on; the option does.
    t.engine[0].set_hotkey("stay", None).unwrap();
    assert!(!t.key(0, hid::KEY_BACKSLASH, true) && !t.key(0, hid::KEY_BACKSLASH, false));
    switch(&t.engine[0], true);
    t.hotkey(0, hid::KEY_BACKSLASH);
    assert!(asked_to_open(&mut events, WAIT));
}

#[test]
fn an_older_seam_under_the_cursor_is_named_instead_of_asked() {
    let mut t = Trio::with_old(true, [false, true, false]);
    switch(&t.engine[0], true);
    t.go(1);
    let mut events = t.engine[0].subscribe();
    t.hotkey(0, hid::KEY_BACKSLASH);
    assert_eq!(Trio::cue(&mut events), Some(("clipboard:old".into(), Some(t.id[1]))));
}

#[test]
fn non_driving_computer_hotkey_explains_why_instead_of_staying_silent() {
    let mut t = Trio::new(false);
    t.engine.iter().for_each(|engine| switch(engine, true));
    t.go(1);
    let mut events = t.engine[2].subscribe();
    t.hotkey(2, hid::KEY_BACKSLASH);
    assert_eq!(Trio::cue(&mut events), Some(("clipboard:notDriving".into(), Some(t.id[1]))));
}

/// SplitMix64, so that a seed gives the same run on every system.
struct Random(u64);

impl Random {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % end
    }
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| value.parse().expect(name))
}

/// Random use of three computers at once. `SEAM_HISTORY_SEED` repeats a run,
/// `SEAM_HISTORY_STEPS` makes it longer. The order of events between computers depends on
/// threads, so a seed repeats the actions, not every interleaving.
#[test]
fn random_use_of_three_computers() {
    let seed = number("SEAM_HISTORY_SEED", 20_261_217);
    let steps = number("SEAM_HISTORY_STEPS", 500);
    println!("SEAM_HISTORY_SEED={seed} SEAM_HISTORY_STEPS={steps}");
    let at = |step: u64| format!("seed {seed}, step {step}");
    let mut random = Random(seed);
    let mut t = trio();
    t.mock[1].clipboard().set_echo_on_write(true);
    let mut on = [true; 3];
    let (mut copies, mut secrets, mut put_back, mut received) = (0u64, 0u64, 0u64, 0usize);

    for step in 0..steps {
        let i = random.below(3) as usize;
        match random.below(100) {
            0..=54 => {
                for _ in 0..=random.below(6) {
                    let content = random_copy(&mut random);
                    let secret = matches!(&content, ClipboardContent::Text { plain, .. } if plain.starts_with("SECRET"));
                    if secret {
                        t.mock[i].clipboard().set_external_private(content);
                        secrets += 1;
                    } else {
                        t.mock[i].clipboard().set_external(content);
                    }
                    copies += 1;
                }
            }
            55..=71 => t.go(i),
            72..=83 => {
                // Put an item back, sometimes while another computer copies and the cursor moves.
                let items = t.engine[i].clipboard_history();
                if items.is_empty() {
                    continue;
                }
                let item = &items[random.below(items.len() as u64) as usize];
                let race = random.below(2) == 0;
                let other = (i + 1) % 3;
                let newer = random_copy(&mut random);
                let newer = if matches!(&newer, ClipboardContent::Text { plain, .. } if plain.starts_with("SECRET")) {
                    text("raced")
                } else {
                    newer
                };
                std::thread::scope(|scope| {
                    if race {
                        let clipboard = t.mock[other].clipboard();
                        scope.spawn(move || clipboard.set_external(newer));
                    }
                    match t.engine[i].restore_clipboard_item(item.id) {
                        Ok(()) => put_back += 1,
                        Err(error) => assert!(
                            !item.restorable || error.to_string().contains("no longer"),
                            "{}: {error}",
                            at(step)
                        ),
                    }
                });
            }
            84..=85 => {
                if let Some(item) = t.engine[i].clipboard_history().first() {
                    t.engine[i].remove_clipboard_item(item.id);
                }
            }
            86 => t.engine[i].clear_clipboard_history(),
            87..=90 => t.mock[i].clipboard().trigger_spurious_change(),
            91..=93 => {
                on[i] = !on[i];
                switch(&t.engine[i], on[i]);
                assert!(t.engine[i].clipboard_history().is_empty(), "{}: not empty after a switch", at(step));
            }
            94..=95 => {
                let mut options = t.engine[i].snapshot().options;
                options.clipboard_sync = !options.clipboard_sync;
                t.engine[i].set_options(options);
            }
            _ => {
                if i > 0 && random.below(4) == 0 {
                    rejoin(&t, i);
                }
            }
        }
        for (i, engine) in t.engine.iter().enumerate() {
            check(engine, on[i], &at(step));
        }
    }

    // Everything comes to rest: no list, clipboard or write count moves any more.
    let state = |t: &Trio| -> Vec<(usize, Vec<u64>)> {
        (0..3)
            .map(|i| (t.mock[i].clipboard().write_count(), t.engine[i].clipboard_history().iter().map(|item| item.id).collect()))
            .collect()
    };
    let deadline = Instant::now() + WAIT;
    let mut before = state(&t);
    loop {
        std::thread::sleep(Duration::from_millis(400));
        let now = state(&t);
        if now == before {
            break;
        }
        assert!(Instant::now() < deadline, "seed {seed}: something goes round in circles");
        before = now;
    }
    // With the sync on everywhere, a last copy reaches all, and is the newest item of each list.
    for engine in &t.engine {
        let mut options = engine.snapshot().options;
        (options.clipboard_sync, options.clipboard_history) = (true, true);
        engine.set_options(options);
    }
    // More than 30 offers in ten seconds are ignored by the others, and with them the newest
    // sequence number; a computer that missed some numbers its next copy too low. That is how
    // the sync protects itself, history or not, so let the window pass and let each one speak.
    std::thread::sleep(Duration::from_secs(11));
    for i in [1, 2] {
        t.copy(i, &format!("word from {i}"));
        std::thread::sleep(Duration::from_millis(300));
    }
    t.go(0);
    t.copy(0, "the last one");
    for to in [1, 2] {
        t.go(to);
        assert!(wait_until(WAIT, || t.holds(to, "the last one")), "seed {seed}: computer {to} is cut off");
        assert!(
            wait_until(WAIT, || t.list(to).first().is_some_and(|item| item == "the last one@computer 1")),
            "seed {seed}: {:?}",
            t.list(to)
        );
    }
    for i in 0..3 {
        received += t.mock[i].clipboard().write_count();
        check(&t.engine[i], true, &format!("seed {seed}, end"));
        // Every password Seam wrote to a clipboard got the private marks, with the history and
        // the sync switched at random on the way, and nothing else did.
        for (written, private) in t.mock[i].clipboard().marked_writes() {
            let secret = matches!(&written, ClipboardContent::Text { plain, .. } if plain.starts_with("SECRET"));
            assert_eq!(private, secret, "seed {seed}: a write on computer {i} has the wrong mark");
        }
    }
    println!("{copies} copies, {secrets} of them private, {put_back} put back, {received} clipboard writes by Seam");
}

/// Computer `i` leaves the Space and joins it again.
fn rejoin(t: &Trio, i: usize) {
    t.engine[i].leave_space();
    assert!(t.engine[i].clipboard_history().is_empty(), "kept after leaving");
    let online = |engine: &Engine| {
        let snapshot = engine.snapshot();
        snapshot.peers.iter().filter(|peer| peer.online && peer.id != snapshot.local.id).count()
    };
    assert!(wait_until(WAIT, || t.engine.iter().enumerate().all(|(n, engine)| n == i || online(engine) == 1)));
    let code = t.engine[0].new_join_code().unwrap();
    t.engine[i].join_space_at(&code, None, &[t.engine[0].listen_addr().unwrap()]).unwrap();
    let other = t.engine[3 - i].listen_addr().unwrap();
    assert!(wait_until(WAIT, || online(&t.engine[0]) == 2));
    let _ = t.engine[i].connect_manual(&other.to_string());
    assert!(wait_until(WAIT, || t.engine.iter().all(|engine| online(engine) == 2)), "computer {i} is back");
    assert!(wait_until(WAIT, || t.engine.iter().all(|engine| engine.snapshot().jump_order == t.id)));
}

/// What must hold for every list at every moment.
fn check(engine: &Engine, on: bool, at: &str) {
    let items = engine.clipboard_history();
    assert!(on || items.is_empty(), "{at}: kept while off");
    assert!(items.len() <= 20, "{at}: {} items", items.len());
    assert!(items.windows(2).all(|pair| pair[0].age_ms <= pair[1].age_ms), "{at}: order");
    let ids: HashSet<u64> = items.iter().map(|item| item.id).collect();
    assert_eq!(ids.len(), items.len(), "{at}: ids");
    let mut texts = HashSet::new();
    let mut bytes = 0;
    for item in &items {
        assert!(!item.preview.contains("SECRET"), "{at}: a private copy is listed");
        assert!(item.preview.chars().count() <= 241, "{at}: preview");
        assert_eq!(item.restorable, item.bytes <= 16 * 1024 * 1024, "{at}: cap of one item");
        if item.restorable {
            bytes += item.bytes;
        }
        // Short numbered texts are whole in their preview: the same one twice is a duplicate.
        assert!(!item.preview.starts_with("copy ") || texts.insert(&item.preview), "{at}: duplicate");
    }
    assert!(bytes <= 64 * 1024 * 1024, "{at}: total cap");
}

fn random_copy(random: &mut Random) -> ClipboardContent {
    const ODD: [&str; 8] = [
        "<img src=x onerror=alert(1)>",
        "</script><script>alert(1)</script>",
        "\u{202E}txt.exe\u{2066}",
        "👩‍👩‍👧‍👦 e\u{301}\u{301}\u{301}",
        "שלום مرحبا",
        "\u{0}\u{1}\u{1b}[31m",
        " \r\n\t ",
        "{{7*7}} ${x} %s%n",
    ];
    match random.below(40) {
        0 => text(""),
        1 => text(&"x".repeat(random.below(3_000_000) as usize)),
        2 => text(&"huge ".repeat(3_400_000)),
        3..=7 => text(ODD[random.below(8) as usize]),
        8..=12 => text(&format!("SECRET {}", random.below(30))),
        13..=15 => picture(random),
        16 => ClipboardContent::Text { plain: format!("copy {}", random.below(40)), html: Some("<b>x</b>".into()) },
        17 => ClipboardContent::Files { paths: vec![std::env::temp_dir().join("seam-history-missing")] },
        _ => text(&format!("copy {}", random.below(40))),
    }
}

fn picture(random: &mut Random) -> ClipboardContent {
    let (width, height) = (1 + random.below(300) as i32, 1 + random.below(40) as i32);
    let mut dib = vec![0u8; 40];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&width.to_le_bytes());
    dib[8..12].copy_from_slice(&height.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib.extend((0..width * height).flat_map(|n| [n as u8, random.below(256) as u8, 9, 255]));
    ClipboardContent::Image { png: seam_clipboard::dib_to_png(&dib).unwrap() }
}
