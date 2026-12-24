//! File dragging on three real engines over loopback: the announcement, and which
//! `FileDragStart` a computer believes. The table has its own tests in
//! `clipboard::file_drag`, the copy itself in `tests/file_drag_e2e.rs`.
//!
//! Simulated: mock displays, keyboards and clipboards; no real drag exists anywhere here.

use seam_net::bulk::{OutboundFileSource, OutboundFileSpec};
use seam_proto::{Button, Message};

use super::jump_stay::Trio;
use super::*;
use crate::clipboard::file_drag::{DragReason, DragSource};

const WAIT: Duration = Duration::from_secs(20);
const KEY_1: u16 = hid::KEY_1;

fn switch(engine: &Engine, on: bool) {
    let mut options = engine.snapshot().options;
    options.file_drag = on;
    engine.set_options(options);
}

fn one_file() -> DragSource {
    DragSource::from_specs(vec![OutboundFileSpec {
        rel_path: "a.txt".into(),
        is_dir: false,
        size: 10,
        source: Some(OutboundFileSource::Synthetic { len: 10, seed: 1 }),
    }])
}

fn start(drag_id: u64, epoch: u64) -> Message {
    Message::FileDragStart { drag_id, epoch, button: Button::Left, total_bytes: 64 * 1024 * 1024, file_count: 1 }
}

impl Trio {
    fn jump(&mut self, to: usize) {
        self.hotkey(0, KEY_1 + to as u16);
        self.wait_active(to);
    }

    fn knows(&self, at: usize, peer: usize) -> bool {
        self.engine[at].file_drags().limit_bytes_with(self.id[peer]).is_some()
    }
}

#[test]
fn off_by_default_and_then_no_computer_knows_another() {
    let mut t = Trio::new(true);
    assert!(t.engine.iter().all(|e| !e.snapshot().options.file_drag && !e.file_drags().is_on()));
    t.jump(1);
    assert!(matches!(t.engine[0].file_drag_begin_with(one_file()), Err(DragReason::Off)));
    // A start from a computer that keeps no rules falls on deaf ears, and gets no answer.
    let epoch = t.engine[1].file_drag_focus_epoch();
    assert!(t.engine[0].file_drag_send_raw(t.id[1], start(7, epoch)));
    t.jump(0);
    t.jump(1);
    assert!(t.engine.iter().all(|e| !e.file_drags().any()));
    assert!((0..3).all(|a| (0..3).all(|b| !t.knows(a, b))));
    assert!(!t.engine[1].file_drag_drop());
}

#[test]
fn the_limit_is_announced_only_while_on_and_taken_back_when_switched_off() {
    let mut t = Trio::new(true);
    switch(&t.engine[0], true);
    // One computer on: it has told the others, and they stay silent.
    t.jump(1);
    t.jump(0);
    assert!((0..3).all(|a| (0..3).all(|b| !t.knows(a, b))));

    switch(&t.engine[1], true);
    assert!(wait_until(WAIT, || t.knows(0, 1) && t.knows(1, 0)));
    assert!(!t.knows(0, 2) && !t.knows(2, 0) && !t.knows(1, 2), "the third computer is off");
    // The beacons are not motion for anybody: the cursor still goes round as before.
    for to in [1, 2, 0] {
        t.jump(to);
    }
    // The smaller limit of the two.
    let mut options = t.engine[1].snapshot().options;
    options.clipboard_max_file_mb = 7;
    t.engine[1].set_options(options);
    assert!(wait_until(WAIT, || t.engine[0].file_drags().limit_bytes_with(t.id[1]) == Some((7 << 20, true))));

    switch(&t.engine[1], false);
    assert!(wait_until(WAIT, || !t.knows(0, 1)), "the zero beacon takes the announcement back");
    assert!(!t.knows(1, 0));
    t.jump(1);
    assert!(matches!(t.engine[0].file_drag_begin_with(one_file()), Err(DragReason::Off)));
}

#[test]
fn a_start_counts_only_from_the_sender_of_the_grant_for_that_focus_and_soon() {
    let mut t = Trio::new(true);
    t.engine.iter().for_each(|e| switch(e, true));
    assert!(wait_until(WAIT, || (0..3).all(|a| (0..3).all(|b| a == b || t.knows(a, b)))));
    let incoming = |t: &Trio| t.engine[1].file_drags().incoming();

    t.jump(1);
    let epoch = t.engine[1].file_drag_focus_epoch();
    // From a computer that did not hand the cursor over.
    assert!(t.engine[2].file_drag_send_raw(t.id[1], start(21, epoch)));
    // From the right one, for a focus that is not this one: older, and one yet to come.
    assert!(t.engine[0].file_drag_send_raw(t.id[1], start(22, epoch - 1)));
    assert!(t.engine[0].file_drag_send_raw(t.id[1], start(23, epoch + 1)));
    // The real one, sent after the forged ones on the same connection; then the same again.
    assert!(t.engine[0].file_drag_send_raw(t.id[1], start(24, epoch)));
    assert!(t.engine[0].file_drag_send_raw(t.id[1], start(24, epoch)));
    assert!(wait_until(WAIT, || !incoming(&t).is_empty()));
    std::thread::sleep(Duration::from_millis(150));
    let drags = incoming(&t);
    assert_eq!(drags.len(), 1);
    assert_eq!((drags[0].drag_id, drags[0].peer, drags[0].epoch), (24, t.id[0], epoch));

    // The cursor goes on: the drag that was never dropped is over on its own.
    t.jump(0);
    assert!(wait_until(WAIT, || incoming(&t).is_empty()));

    // A grant that is old: the start comes too late to be the drag that crossed with it.
    t.jump(1);
    let epoch = t.engine[1].file_drag_focus_epoch();
    std::thread::sleep(Duration::from_millis(2 * seam_core::HANDOFF_CARRY_WINDOW_MS + 300));
    assert!(t.engine[0].file_drag_send_raw(t.id[1], start(25, epoch)));
    std::thread::sleep(Duration::from_millis(300));
    assert!(incoming(&t).is_empty());
    assert!(!t.engine[1].file_drag_drop());
}

/// Every kind of message that existed before file dragging (`Message` variants 0 to 28), and
/// the notes that ride in a `Motion` with epoch 0 and sequence 0: the hand-off echo (1), the
/// platform (2), "Stay here" (3 to 5) and the clipboard history (20, 21).
const KINDS_BEFORE: [&str; 36] = [
    "Hello", "Displays", "Layout", "SpaceOptions", "Focus", "FocusGrant", "FocusTake", "ReleaseAll", "Motion",
    "MouseButton", "Scroll", "Key", "KeyRepeat", "Ping", "Pong", "Clipboard", "SpaceState", "JoinRequest", "JoinReply",
    "MemberRejected", "ClipboardBulkEndpoint", "ClipboardOffer", "LayoutApplyError", "TopologyLayout", "ClipboardCancel",
    "ClipboardFileOffer", "ClipboardFileRequest", "ClipboardFileUnavailable", "Availability",
    "Note(1)", "Note(2)", "Note(3)", "Note(4)", "Note(5)", "Note(20)", "Note(21)",
];

/// Condition "off": real engines over loopback, and a list of every message and every motion
/// that reached each of them from another, through connecting, focus changes, a copy, a
/// computer that leaves and joins again. Off, the list holds nothing that was not sent before
/// this feature existed. On, the same run does show the announcement, so the list would have
/// caught it.
///
/// What it records is what arrives (control stream, input path and motion datagrams); frames
/// that `seam-net` answers itself, like keepalives, are not part of it and are unchanged.
#[test]
fn with_the_option_off_no_computer_is_sent_anything_that_was_not_sent_before() {
    for on in [false, true] {
        let mut t = Trio::new(true);
        if on {
            t.engine.iter().for_each(|e| switch(e, true));
            assert!(wait_until(WAIT, || t.knows(0, 1) && t.knows(1, 0)));
        }
        for to in [1, 2, 0, 1] {
            t.jump(to);
            // The hand moves on: motion for the computer the cursor is on now.
            for step in 0..5 {
                let _ = t.mock[0].emit(seam_platform::CapturedEvent::Move { x: 300.0 + step as f64, y: 200.0, dx: 3.0, dy: 1.0 });
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        t.mock[1].clipboard().set_external(seam_clipboard::ClipboardContent::Text { plain: "a word".into(), html: None });
        t.jump(0);
        // Switching other options, and this one "off" again while it is off, says nothing new.
        if !on {
            let mut options = t.engine[0].snapshot().options;
            options.clipboard_max_file_mb = 77;
            options.file_drag = false;
            t.engine[0].set_options(options);
        }
        // The third computer leaves and joins again: new connections all round.
        t.engine[2].leave_space();
        assert!(wait_until(WAIT, || t.engine[0].snapshot().peers.iter().all(|p| p.id != t.id[2] || !p.online)));
        let code = t.engine[0].new_join_code().unwrap();
        let first = t.engine[0].listen_addr().unwrap();
        t.engine[2].join_space_at(&code, None, &[first]).unwrap();
        let second = t.engine[1].listen_addr().unwrap();
        let _ = t.engine[2].connect_manual(&second.to_string());
        assert!(wait_until(WAIT, || t.engine[0].snapshot().peers.iter().any(|p| p.id == t.id[2] && p.online)
            && t.engine[2].snapshot().peers.iter().filter(|p| p.online).count() >= 2));
        if on {
            assert!(wait_until(WAIT, || t.knows(0, 2) && t.knows(2, 0)));
        }
        t.jump(1);
        t.jump(0);
        std::thread::sleep(Duration::from_millis(300));

        let mut kinds: Vec<String> = t.engine.iter().flat_map(|e| e.file_drags().recorded()).collect();
        let total = kinds.len();
        kinds.sort();
        kinds.dedup();
        // The list is a real one: it saw the grants, the focus, the motion and the old notes.
        for expected in ["FocusGrant", "Focus", "Motion", "Displays", "ClipboardOffer"] {
            assert!(kinds.iter().any(|k| k == expected), "on: {on}; {expected} is missing in {kinds:?}");
        }
        assert!(total > 30, "on: {on}; only {total} messages were seen");
        let new: Vec<&String> = kinds.iter().filter(|k| !KINDS_BEFORE.contains(&k.as_str())).collect();
        if on {
            assert_eq!(new, ["Note(30)"], "on: only the announcement is new; no drag was begun");
        } else {
            assert!(new.is_empty(), "off, yet something new was sent: {new:?}");
            assert!(t.engine.iter().all(|e| !e.file_drags().any()));
            assert!((0..3).all(|a| (0..3).all(|b| !t.knows(a, b))));
        }
    }
}

#[test]
fn off_guard_ignores_drag_traffic_and_keeps_the_link() {
    let mut t = Trio::new(true);
    let downloads = t.dir[1].join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    t.jump(1);
    let epoch = t.engine[1].file_drag_focus_epoch();
    let send = |message| assert!(t.engine[0].file_drag_send_raw(t.id[1], message));
    for _ in 0..2 {
        send(Message::Motion(seam_core::file_drag::beacon(100)));
        send(Message::FileDragOffer {
            drag_id: 77, transfer_id: crate::DRAG_TRANSFER_BIT | 9, offset: 0, last: true,
            entries: vec![seam_proto::PromisedEntry {
                rel_path: "test.txt".into(), is_dir: false, size: 64 << 20, modified_ms: 0,
            }],
        });
        send(start(77, epoch));
        send(Message::FileDragPicture { drag_id: 77, png: crate::clipboard::file_drag::test_picture(8, 8) });
        for kind in [1, 2, 3, 4, 5, 6, 7, 8, 255] {
            send(Message::FileDragNote { drag_id: 77, kind, detail: 0 });
        }
    }
    let drags = t.engine[1].file_drags();
    assert!(wait_until(WAIT, || {
        let seen = drags.recorded();
        let count = |name| seen.iter().filter(|k| *k == name).count();
        count("Note(30)") >= 1 && count("FileDragOffer") == 2 && count("FileDragStart") == 2
            && count("FileDragPicture") == 2 && count("FileDragNote") == 18
    }), "received {:?}", drags.recorded());
    assert!(!drags.is_on() && !drags.any() && drags.incoming().is_empty());
    assert!(!t.engine[1].snapshot().options.file_drag);
    // An ordinary message in the other direction still gets through.
    t.mock[1].clipboard().set_external(seam_clipboard::ClipboardContent::Text {
        plain: "still connected".into(), html: None,
    });
    assert!(wait_until(WAIT, || t.engine[0].file_drags().recorded().iter().any(|k| k == "ClipboardOffer")));
    let replies = t.engine[0].file_drags().recorded();
    assert!(replies.iter().all(|k| !k.starts_with("FileDrag") && k != "Note(30)"));
    assert_eq!(std::fs::read_dir(downloads).unwrap().count(), 0);
}

#[test]
fn off_guard_space_options_keep_drag_local() {
    let t = Trio::new(true);
    let mut opts = t.engine[0].snapshot().options;
    opts.file_drag = true;
    opts.combine_devices = false;
    t.engine[0].set_options(opts);
    assert!(t.engine[0].file_drags().is_on());
    assert!(wait_until(WAIT, || !t.engine[1].snapshot().options.combine_devices));
    assert!(!t.engine[1].snapshot().options.file_drag);
    assert!(!t.engine[1].file_drags().is_on());
    assert!(wait_until(WAIT, || {
        let saved = crate::Config::load_or_create(&t.dir[1], None, None).unwrap();
        !saved.options.combine_devices && !saved.options.file_drag
    }));
}
