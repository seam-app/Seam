//! The clipboard manager with a history, on a mock clipboard. Received content is handed to the
//! bulk handler directly, with the header an older or a newer Seam would send.

use seam_clipboard::MockClipboard;
use seam_net::bulk::{BulkHandler, BulkPayloadHeader, BulkTransferHeader};

use super::super::{DaemonBulkHandler, MAX_INLINE_CLIPBOARD_BYTES};
use super::*;

const PEER: HostId = HostId::from_u128(0xB);

fn text(plain: &str) -> ClipboardContent {
    ClipboardContent::Text { plain: plain.into(), html: None }
}

struct Rig {
    manager: Arc<ClipboardManager>,
    clipboard: MockClipboard,
    handler: DaemonBulkHandler,
    events: broadcast::Receiver<EngineEvent>,
    downloads: std::path::PathBuf,
    /// Messages this computer sent to all others.
    sent: Arc<Mutex<Vec<seam_proto::Message>>>,
    seq: u64,
}

impl Rig {
    fn new() -> Self {
        let downloads = std::env::temp_dir().join(format!("seam-history-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&downloads).unwrap();
        let clipboard = MockClipboard::new();
        let (events_tx, events) = broadcast::channel(4096);
        let manager = ClipboardManager::new(
            HostId::from_u128(0xA),
            Arc::new(clipboard.clone()),
            Some(downloads.clone()),
            true,
            100,
            events_tx,
        );
        manager.start_watching();
        let handler = DaemonBulkHandler {
            backend: Arc::clone(&manager.backend),
            state: Arc::clone(&manager.state),
            transfers: Arc::clone(&manager.transfers),
            active_inbound_bytes: Arc::clone(&manager.active_inbound_bytes),
            has_pending_local_offer: Arc::clone(&manager.has_pending_local_offer),
            history: Arc::clone(&manager.history),
            write_order: Arc::clone(&manager.write_order),
        };
        let mut rig = Self { manager, clipboard, handler, events, downloads, sent: Arc::default(), seq: 0 };
        rig.enter_space();
        rig.manager.set_history(true);
        rig
    }

    fn enter_space(&mut self) {
        let auth = seam_net::bulk::BulkNoiseAuth::Psk([7; 32]);
        let sent = Arc::clone(&self.sent);
        self.manager
            .on_space_started(
                auth,
                Some(std::net::SocketAddr::from(([127, 0, 0, 1], 0))),
                0,
                Arc::new(|_, _| true),
                Arc::new(move |message| sent.lock().unwrap().push(message.clone())),
            )
            .unwrap();
    }

    /// Text arrives from the other computer in a transfer named `name`.
    fn receive(&mut self, plain: &str, name: &str) {
        self.receive_content(text(plain), name);
    }

    fn receive_content(&mut self, content: ClipboardContent, name: &str) {
        self.seq = self.seq.max(self.manager.state.lock().unwrap().lamport_seq) + 1;
        let payload = match &content {
            ClipboardContent::Text { plain, .. } => {
                BulkPayloadHeader::InlineText { plain_len: plain.len() as u32, html_len: 0 }
            }
            _ => BulkPayloadHeader::InlineImage { png_len: content.inline_len() as u32 },
        };
        let header = BulkTransferHeader {
            transfer_id: self.seq,
            seq: self.seq,
            summary_name: name.into(),
            total_bytes: content.inline_len() as u64,
            payload,
        };
        assert!(self.handler.accept_transfer(PEER, &header).unwrap().is_none());
        match content {
            ClipboardContent::Text { plain, html } => {
                self.handler.on_inline_text(PEER, self.seq, self.seq, plain, html)
            }
            ClipboardContent::Image { png } => self.handler.on_inline_image(PEER, self.seq, self.seq, png),
            ClipboardContent::Files { .. } => unreachable!(),
        }
        self.handler.on_inbound_finished(PEER, self.seq, Ok(()));
    }

    /// The same transfer of `plain` once more under the sequence number `seq`, named `name`.
    fn receive_as(&mut self, plain: &str, name: &str, seq: u64) {
        let header = BulkTransferHeader {
            transfer_id: self.seq + 1_000,
            seq,
            summary_name: name.into(),
            total_bytes: plain.len() as u64,
            payload: BulkPayloadHeader::InlineText { plain_len: plain.len() as u32, html_len: 0 },
        };
        assert!(self.handler.accept_transfer(PEER, &header).unwrap().is_none());
        self.handler.on_inline_text(PEER, header.transfer_id, seq, plain.into(), None);
        self.handler.on_inbound_finished(PEER, header.transfer_id, Ok(()));
    }

    /// Whether Seam wrote the clipboard with the private marks, write by write.
    fn marks(&self) -> Vec<bool> {
        self.clipboard.write_marks()
    }

    fn list(&self) -> Vec<String> {
        self.manager.history().into_iter().map(|(item, _)| item.preview).collect()
    }

    fn id(&self, preview: &str) -> u64 {
        self.manager.history().into_iter().find(|(item, _)| item.preview == preview).expect(preview).0.id
    }

    fn offers(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.manager.shutdown();
        let _ = std::fs::remove_dir_all(&self.downloads);
    }
}

#[test]
fn own_copies_and_received_ones_are_listed_with_their_origin() {
    let mut rig = Rig::new();
    rig.clipboard.set_external(text("mine"));
    rig.receive("theirs", ORDINARY_TEXT);
    let items = rig.manager.history();
    assert_eq!(rig.list(), ["theirs", "mine"]);
    assert_eq!(items[0].0.source, HistorySource::Computer(PEER.to_string()));
    assert_eq!(items[1].0.source, HistorySource::ThisComputer);
}

#[test]
fn a_private_copy_is_offered_as_before_and_never_listed() {
    let mut rig = Rig::new();
    rig.clipboard.set_external(text("hunter2"));
    assert_eq!(rig.list(), ["hunter2"]);
    rig.clipboard.set_external(text("between"));
    rig.clipboard.set_external_private(text("hunter2"));
    assert_eq!(rig.list(), ["between"], "its earlier copy goes too");
    assert_eq!(rig.offers(), 3, "the sync does not look at marks");
    assert_eq!(rig.manager.state.lock().unwrap().local_mark, CopyMark::Private);

    // The same password without its mark, here and from the other computer.
    rig.clipboard.set_external(text("more"));
    assert_eq!(rig.manager.state.lock().unwrap().local_mark, CopyMark::Ordinary);
    rig.clipboard.set_external(text("hunter2"));
    rig.receive("hunter2", ORDINARY_TEXT);
    assert_eq!(rig.list(), ["more", "between"]);
}

#[test]
fn a_copy_repeated_from_a_password_manager_is_sent_as_private() {
    let rig = Rig::new();
    rig.clipboard.set_external(text("hunter2"));
    rig.clipboard.set_external_private(text("hunter2"));
    assert_eq!(rig.offers(), 1);
    assert_eq!(rig.manager.state.lock().unwrap().local_mark, CopyMark::Private);
    assert!(rig.list().is_empty());
}

#[test]
fn received_private_or_unmarked_content_is_written_but_not_listed() {
    for (name, echo) in [(PRIVATE_TEXT, false), (PRIVATE_TEXT, true), (TEXT, false), (TEXT, true)] {
        let mut rig = Rig::new();
        rig.clipboard.set_echo_on_write(echo);
        rig.receive("hunter2", name);
        assert_eq!(rig.clipboard.current(), Some(text("hunter2")), "the sync works as before");
        // The system announces its clipboard again: there the content has no mark.
        rig.clipboard.trigger_spurious_change();
        assert!(rig.list().is_empty(), "{name}, echo {echo}");
        // Also when the history or the Space starts over at that moment.
        rig.manager.set_history(false);
        rig.manager.set_history(true);
        rig.clipboard.trigger_spurious_change();
        rig.manager.on_space_stopped();
        rig.enter_space();
        rig.clipboard.trigger_spurious_change();
        assert!(rig.list().is_empty(), "{name}, echo {echo}, after starting over");
        rig.clipboard.set_external(text("next"));
        assert_eq!(rig.list(), ["next"]);
    }
}

#[test]
fn private_content_received_while_the_history_is_off_is_not_listed_when_it_comes_on() {
    let mut rig = Rig::new();
    rig.manager.set_history(false);
    rig.receive("hunter2", PRIVATE_TEXT);
    rig.manager.on_space_stopped();
    rig.enter_space();
    rig.manager.set_history(true);
    rig.clipboard.trigger_spurious_change();
    assert!(rig.list().is_empty());
}

#[test]
fn the_names_tell_the_three_cases_apart_and_look_the_same_to_the_user() {
    let image = ClipboardContent::Image { png: vec![1] };
    for (content, plain) in [(text("a"), TEXT), (image, IMAGE)] {
        let ordinary = CopyMark::transfer_name(&content, CopyMark::Ordinary).unwrap();
        let private = CopyMark::transfer_name(&content, CopyMark::Private).unwrap();
        assert_eq!(CopyMark::transfer_name(&content, CopyMark::Unknown), Some(plain), "passed on as it came");
        assert_eq!(CopyMark::of_transfer(ordinary), CopyMark::Ordinary);
        assert_eq!(CopyMark::of_transfer(private), CopyMark::Private);
        assert_eq!(CopyMark::of_transfer(plain), CopyMark::Unknown, "what an older Seam sends");
        assert_eq!(CopyMark::display_name(ordinary), plain);
        assert_eq!(CopyMark::display_name(private), plain);
    }
    assert!(CopyMark::transfer_name(&ClipboardContent::Files { paths: vec![] }, CopyMark::Private).is_none());
}

#[test]
fn putting_back_makes_exactly_one_offer_and_no_second_item() {
    for echo in [false, true] {
        let mut rig = Rig::new();
        rig.clipboard.set_echo_on_write(echo);
        rig.receive("from there", ORDINARY_TEXT);
        rig.clipboard.set_external(text("from here"));
        let offers = rig.offers();

        rig.manager.restore_from_history(rig.id("from there")).unwrap();
        rig.clipboard.trigger_spurious_change();
        assert_eq!(rig.clipboard.current(), Some(text("from there")));
        assert_eq!(rig.offers(), offers + 1, "echo {echo}");
        assert_eq!(rig.list(), ["from there", "from here"]);
        assert_eq!(rig.manager.history()[0].0.source, HistorySource::Computer(PEER.to_string()));

        // The same one again: it is on the clipboard already.
        rig.manager.restore_from_history(rig.id("from there")).unwrap();
        assert_eq!(rig.offers(), offers + 1, "echo {echo}");
    }
}

#[test]
fn errors_name_no_content_and_a_missing_item_changes_nothing() {
    let rig = Rig::new();
    rig.clipboard.set_external(text("hunter2"));
    let id = rig.id("hunter2");
    rig.manager.remove_from_history(id);
    let error = rig.manager.restore_from_history(id).unwrap_err().to_string();
    assert_eq!(error, "This item is no longer in the history.");
    assert_eq!(rig.clipboard.write_count(), 0);
}

#[test]
fn off_leaving_and_quitting_wipe() {
    let mut rig = Rig::new();
    rig.clipboard.set_external(text("one"));
    rig.manager.set_history(false);
    assert!(rig.list().is_empty());
    rig.clipboard.set_external(text("while off"));
    rig.manager.set_history(true);
    assert!(rig.list().is_empty());

    rig.clipboard.set_external(text("two"));
    rig.manager.on_space_stopped();
    assert!(rig.list().is_empty());
    rig.clipboard.set_external(text("outside a Space"));
    assert!(rig.list().is_empty());
    rig.enter_space();
    assert!(rig.list().is_empty());

    rig.clipboard.set_external(text("three"));
    assert_eq!(rig.list(), ["three"]);
    rig.manager.shutdown();
    assert!(rig.list().is_empty());
}

#[test]
fn a_copy_that_was_being_read_when_the_history_was_wiped_is_dropped() {
    let rig = Rig::new();
    let ticket = rig.manager.history.ticket().unwrap();
    rig.manager.set_history(false);
    rig.manager.set_history(true);
    rig.manager.history.record(ticket, &Arc::new(text("late")), HistorySource::ThisComputer);
    assert!(rig.list().is_empty());
}

#[test]
fn the_history_works_with_the_sync_off_and_offers_nothing() {
    let rig = Rig::new();
    rig.manager.set_options(false, 100);
    rig.clipboard.set_external(text("one"));
    rig.clipboard.set_external_private(text("hunter2"));
    rig.clipboard.set_external(text("two"));
    rig.manager.restore_from_history(rig.id("one")).unwrap();
    assert_eq!(rig.clipboard.current(), Some(text("one")));
    assert_eq!(rig.list(), ["one", "two"]);
    assert_eq!(rig.offers(), 0);
}

#[test]
fn a_copy_too_large_to_sync_is_listed_by_name_only() {
    let rig = Rig::new();
    rig.clipboard.set_external(text(&"x".repeat(MAX_INLINE_CLIPBOARD_BYTES + 1)));
    let items = rig.manager.history();
    assert_eq!(items.len(), 1);
    assert!(!items[0].0.restorable);
    assert!(rig.manager.restore_from_history(items[0].0.id).is_err());
    assert_eq!(rig.offers(), 0, "as before");
}

#[test]
fn a_picture_gets_its_thumbnail_from_the_worker_and_the_window_hears_of_it() {
    let mut rig = Rig::new();
    // 2 x 1 pixels, as Windows puts them on the clipboard.
    let mut dib = vec![0u8; 48];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&2i32.to_le_bytes());
    dib[8..12].copy_from_slice(&1i32.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    rig.receive_content(ClipboardContent::Image { png: seam_clipboard::dib_to_png(&dib).unwrap() }, ORDINARY_IMAGE);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while rig.manager.history()[0].0.thumbnail.is_none() {
        assert!(std::time::Instant::now() < deadline, "no thumbnail");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(rig.manager.history()[0].0.size, Some((2, 1)));
    let mut heard = 0;
    while let Ok(event) = rig.events.try_recv() {
        heard += u32::from(matches!(event, EngineEvent::ClipboardHistoryChanged));
    }
    assert!(heard >= 3, "on, the copy, its thumbnail: {heard}");
}

/// Input threads call these. They must not wait for the history, whatever it is busy with.
#[test]
fn input_paths_never_wait_for_the_history() {
    let rig = Rig::new();
    rig.clipboard.set_external(text("a"));
    let manager = Arc::clone(&rig.manager);
    let busy = rig.manager.history.shared.lock();
    let writing = rig.manager.write_order.lock().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        manager.notify_input_activity();
        manager.on_active_host_changed(PEER);
        manager.on_active_host_changed(HostId::from_u128(0xA));
        let _ = manager.try_peer_bulk_tx_bytes(PEER);
        let _ = manager.transfers_snapshot();
        let _ = done_tx.send(());
    });
    let finished = done_rx.recv_timeout(Duration::from_secs(20));
    drop((busy, writing));
    assert!(finished.is_ok(), "an input path waited for the clipboard history");
}

/// Everything the manager logs at any level while it handles secrets, errors and put-backs.
#[test]
fn no_content_reaches_the_log() {
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let sink = Sink::default();
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let mut rig = Rig::new();
        rig.clipboard.set_echo_on_write(true);
        rig.clipboard.set_external(text("CANARY own"));
        rig.clipboard.trigger_spurious_change();
        rig.clipboard.set_external_private(text("CANARY secret"));
        rig.receive("CANARY received", ORDINARY_TEXT);
        rig.receive("CANARY private", PRIVATE_TEXT);
        rig.receive("CANARY old", TEXT);
        rig.manager.restore_from_history(rig.id("CANARY own")).unwrap();
        let _ = rig.manager.restore_from_history(u64::MAX);
        rig.manager.clear_history();
        assert!(std::fs::read_dir(&rig.downloads).unwrap().next().is_none(), "something was written to disk");
    });
    let log = String::from_utf8_lossy(&sink.0.lock().unwrap()).into_owned();
    assert!(!log.is_empty(), "the capture works");
    assert!(!log.contains("CANARY"), "{log}");
}

#[test]
fn unlisted_or_refused_secret_is_never_republished_as_ordinary() {
    // 1. After leaving and rejoining a Space, a spurious OS change for a previously received
    //    private copy (now unmarked on this clipboard) must stay marked private when published.
    let mut rig = Rig::new();
    rig.receive("hunter2", PRIVATE_TEXT);
    rig.manager.on_space_stopped();
    rig.enter_space();
    rig.clipboard.trigger_spurious_change();
    assert!(rig.list().is_empty());
    assert_eq!(
        rig.manager.state.lock().unwrap().local_mark,
        CopyMark::Private,
        "received secret re-announced after rejoin must not be published as ordinary"
    );

    // 2. Without rejoining: OS CRLF / HTML normalization of a received private copy changes
    //    content_id (bypassing suppressed_content_ids), yet must still stay private.
    let mut rig = Rig::new();
    rig.receive_content(
        ClipboardContent::Text { plain: "line1\nline2".into(), html: Some("<b>x</b>".into()) },
        PRIVATE_TEXT,
    );
    rig.clipboard.set_external(ClipboardContent::Text { plain: "line1\r\nline2".into(), html: None });
    assert!(rig.list().is_empty());
    assert_eq!(
        rig.manager.state.lock().unwrap().local_mark,
        CopyMark::Private,
        "normalized echo of received secret must not be published as ordinary"
    );

    // 3. A locally refused secret copied again without a mark must also stay private on the wire.
    let rig = Rig::new();
    rig.clipboard.set_external_private(text("hunter2"));
    rig.clipboard.set_external(text("other"));
    rig.clipboard.set_external(text("hunter2"));
    assert_eq!(rig.list(), ["other"]);
    assert_eq!(
        rig.manager.state.lock().unwrap().local_mark,
        CopyMark::Private,
        "previously refused secret must not be published as ordinary"
    );
}

#[test]
fn failed_file_promise_and_failed_restore_keep_unlisted_protection() {
    // 1. Eager fallback (e.g. Linux X11 where offer_files returns Err): the clipboard still holds
    //    the previous unlisted content until files finish downloading and are written.
    let mut rig = Rig::new();
    rig.clipboard.set_promises_unavailable(true);
    rig.receive("older-secret", TEXT);
    rig.seq = rig.seq.max(rig.manager.state.lock().unwrap().lamport_seq) + 1;
    rig.manager.on_message(
        PEER,
        seam_proto::Message::ClipboardFileOffer {
            meta: seam_proto::ClipboardMeta {
                seq: rig.seq,
                origin: PEER,
                kind: seam_proto::ClipboardKind::Files,
                summary_name: "a.txt".into(),
                total_bytes: 10,
                file_count: 1,
            },
            content_id: [9; 32],
            transfer_id: 99,
            offset: 0,
            last: true,
            entries: vec![seam_proto::PromisedEntry {
                rel_path: "a.txt".into(),
                is_dir: false,
                size: 10,
                modified_ms: 0,
            }],
        },
    );
    // File transfer never completes; OS emits a spurious notice while clipboard still holds older-secret.
    rig.clipboard.trigger_spurious_change();
    assert!(rig.list().is_empty(), "unlisted content leaked after failed offer_files: {:?}", rig.list());

    // 2. Failed restore_from_history must not clear `unlisted` while the clipboard was not overwritten.
    let mut rig = Rig::new();
    rig.clipboard.set_external(text("ordinary"));
    let ordinary_id = rig.id("ordinary");
    rig.receive("old-secret\nline2", TEXT);
    rig.clipboard.set_fail_writes(true);
    assert!(rig.manager.restore_from_history(ordinary_id).is_err());
    rig.clipboard.set_fail_writes(false);
    // Clipboard still holds the unlisted secret; OS announces it with CRLF.
    rig.clipboard.set_external(text("old-secret\r\nline2"));
    assert_eq!(rig.list(), ["ordinary"], "unlisted content leaked after failed restore");
}

#[test]
fn putting_back_received_item_after_peer_copied_something_else_offers_it() {
    // 1. Peer A sent "from there", then Peer A copied "newer" (ClipboardOffer). Clicking
    //    "from there" in our history must offer it back to Peer A, not be suppressed as an echo.
    let mut rig = Rig::new();
    rig.receive("from there", ORDINARY_TEXT);
    rig.seq = rig.seq.max(rig.manager.state.lock().unwrap().lamport_seq) + 1;
    rig.manager.on_message(
        PEER,
        seam_proto::Message::ClipboardOffer(seam_proto::ClipboardMeta {
            seq: rig.seq,
            origin: PEER,
            kind: seam_proto::ClipboardKind::Text,
            summary_name: "Text".into(),
            total_bytes: 5,
            file_count: 1,
        }),
    );
    let offers = rig.offers();
    rig.manager.restore_from_history(rig.id("from there")).unwrap();
    assert_eq!(rig.offers(), offers + 1, "explicit put-back must not be swallowed by suppressed_content_ids");

    // 2. With synchronous OS echo on write, putting back an item previously delivered to PEER
    //    must still clear peer_delivered so PEER receives it again.
    let mut rig = Rig::new();
    rig.clipboard.set_echo_on_write(true);
    rig.clipboard.set_external(text("early"));
    let early_cid = rig.manager.state.lock().unwrap().local_content.as_ref().unwrap().1;
    rig.manager.state.lock().unwrap().peer_delivered.insert(PEER, early_cid);
    rig.receive("late", ORDINARY_TEXT);
    rig.manager.restore_from_history(rig.id("early")).unwrap();
    assert!(
        !rig.manager.state.lock().unwrap().peer_delivered.contains_key(&PEER),
        "put-back with echo_on_write must clear peer_delivered"
    );
}

// --- The private mark on the receiving computer --------------------------------------------------

/// What a password manager marked on the sending computer is written here with this system's
/// own marks. The history, which is off by default, has no say in that.
#[test]
fn received_private_content_is_written_with_the_private_marks() {
    let image = || ClipboardContent::Image { png: seam_clipboard::dib_to_png(&one_pixel()).unwrap() };
    for history in [true, false] {
        for echo in [false, true] {
            let mut rig = Rig::new();
            rig.manager.set_history(history);
            rig.clipboard.set_echo_on_write(echo);

            rig.receive("hunter2", PRIVATE_TEXT);
            assert_eq!(rig.clipboard.current(), Some(text("hunter2")));
            assert!(rig.clipboard.current_is_private(), "history {history}, echo {echo}");
            rig.receive_content(image(), PRIVATE_IMAGE);
            assert_eq!(rig.clipboard.current(), Some(image()));
            assert_eq!(rig.marks(), [true, true], "history {history}, echo {echo}");
            // The system announces its clipboard again, now with the mark.
            rig.clipboard.trigger_spurious_change();
            assert!(rig.list().is_empty());
            assert_eq!(rig.offers(), 0, "what was received is not offered back");
        }
    }
}

fn one_pixel() -> Vec<u8> {
    let mut dib = vec![0u8; 44];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&1i32.to_le_bytes());
    dib[8..12].copy_from_slice(&1i32.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib
}

/// Nothing changes for content without a mark: from this version ("Copied") and from an older
/// one, whose plain name cannot say whether it looked.
#[test]
fn received_content_without_a_mark_is_written_without_marks_as_before() {
    for history in [true, false] {
        let mut rig = Rig::new();
        rig.manager.set_history(history);
        let image = ClipboardContent::Image { png: seam_clipboard::dib_to_png(&one_pixel()).unwrap() };
        rig.receive("copied", ORDINARY_TEXT);
        rig.receive("from 0.8.5", TEXT);
        rig.receive_content(image.clone(), ORDINARY_IMAGE);
        rig.receive_content(image.clone(), IMAGE);
        rig.receive("a name nobody sends", "Clipboard");
        assert_eq!(rig.marks(), [false; 5], "history {history}");
        assert!(!rig.clipboard.current_is_private());
        assert_eq!(rig.clipboard.current(), Some(text("a name nobody sends")));
        // Only what the sender looked at is listed, as before: the picture, then the text.
        assert_eq!(rig.list(), if history { vec!["", "copied"] } else { vec![] }, "history {history}");
    }
}

/// The names are the wire: 0.8.6-beta.2 sends and reads exactly these, 0.8.5 the plain two.
#[test]
fn the_names_on_the_wire_are_frozen() {
    assert_eq!([TEXT, ORDINARY_TEXT, PRIVATE_TEXT], ["Text", "Copied text", "Private text"]);
    assert_eq!([IMAGE, ORDINARY_IMAGE, PRIVATE_IMAGE], ["Image.png", "Copied image.png", "Private image.png"]);
}

/// The mark is needed for the write, so it is remembered while the history is off and across a
/// wipe between the header of a transfer and its content. What the history may list is as before.
#[test]
fn the_mark_of_a_transfer_survives_the_history_being_switched_meanwhile() {
    for (name, private) in [(PRIVATE_TEXT, true), (ORDINARY_TEXT, false)] {
        for (before, after) in [(false, true), (true, false), (true, true), (false, false)] {
            let rig = Rig::new();
            rig.manager.set_history(before);
            let header = BulkTransferHeader {
                transfer_id: 1,
                seq: 1,
                summary_name: name.into(),
                total_bytes: 7,
                payload: BulkPayloadHeader::InlineText { plain_len: 7, html_len: 0 },
            };
            assert!(rig.handler.accept_transfer(PEER, &header).unwrap().is_none());
            // Off and on again is a wipe, also when it ends where it began.
            rig.manager.set_history(!before);
            rig.manager.set_history(after);
            rig.handler.on_inline_text(PEER, 1, 1, "hunter2".into(), None);
            assert_eq!(rig.marks(), [private], "{name}, history {before} then {after}");
            rig.clipboard.trigger_spurious_change();
            assert!(rig.list().is_empty(), "announced before a wipe: not listed, {name}, {before} then {after}");
        }
    }
    // Without any switch an ordinary copy is listed, and one announced while the history was off
    // is not: both as before.
    let mut rig = Rig::new();
    rig.receive("listed", ORDINARY_TEXT);
    assert_eq!(rig.list(), ["listed"]);
}

/// A marked item that arrives is never in this computer's list, and an earlier unmarked copy of
/// the same text leaves it.
#[test]
fn a_received_private_item_is_not_listed_and_takes_its_unmarked_copy_out_of_the_list() {
    let mut rig = Rig::new();
    rig.clipboard.set_echo_on_write(true);
    rig.clipboard.set_external(text("hunter2"));
    rig.receive("other", ORDINARY_TEXT);
    assert_eq!(rig.list(), ["other", "hunter2"]);
    rig.receive("hunter2", PRIVATE_TEXT);
    assert_eq!(rig.list(), ["other"]);
    rig.clipboard.trigger_spurious_change();
    rig.manager.set_history(false);
    rig.manager.set_history(true);
    rig.clipboard.trigger_spurious_change();
    assert!(rig.list().is_empty());
    assert_eq!(rig.marks(), [false, true]);
}

/// The known limit "a late private mark may never reach the peer", on the sending computer: the
/// same text is copied again, now from a password manager, after the other computer got it.
#[test]
fn a_private_mark_found_later_sends_the_copy_again_to_a_computer_that_has_it() {
    let rig = Rig::new();
    let other = HostId::from_u128(0xC);
    rig.clipboard.set_external(text("hunter2"));
    let cid = rig.manager.state.lock().unwrap().local_content.as_ref().unwrap().1;
    {
        let mut st = rig.manager.state.lock().unwrap();
        st.peer_delivered.insert(PEER, cid);
        st.peer_delivered.insert(other, [9; 32]);
    }
    // Announced again without a mark: nothing to send.
    rig.clipboard.trigger_spurious_change();
    assert!(rig.manager.state.lock().unwrap().peer_delivered.contains_key(&PEER));

    rig.clipboard.set_external_private(text("hunter2"));
    let st = rig.manager.state.lock().unwrap();
    assert_eq!(st.local_mark, CopyMark::Private);
    assert!(!st.peer_delivered.contains_key(&PEER), "it goes there again, as private");
    assert_eq!(st.peer_delivered.get(&other), Some(&[9; 32]), "what another computer has is something else");
    drop(st);
    assert_eq!(rig.offers(), 1, "the same copy, no new offer");
}

/// The same limit on the receiving computer: the copy arrives a second time, marked.
#[test]
fn a_copy_that_arrives_again_as_private_gets_the_marks_and_leaves_the_list() {
    // Still on the clipboard: written again with the marks.
    let mut rig = Rig::new();
    rig.receive("hunter2", ORDINARY_TEXT);
    assert_eq!(rig.list(), ["hunter2"]);
    let seq = rig.seq;
    rig.receive_as("hunter2", PRIVATE_TEXT, seq);
    assert_eq!(rig.marks(), [false, true]);
    assert!(rig.clipboard.current_is_private());
    assert!(rig.list().is_empty());

    // This computer has copied something else since: its clipboard stays, the list is corrected.
    let mut rig = Rig::new();
    rig.receive("hunter2", ORDINARY_TEXT);
    let seq = rig.seq;
    rig.clipboard.set_external(text("newer"));
    assert_eq!(rig.list(), ["newer", "hunter2"]);
    rig.receive_as("hunter2", PRIVATE_TEXT, seq);
    assert_eq!(rig.clipboard.current(), Some(text("newer")));
    assert_eq!(rig.marks(), [false], "not written a second time");
    assert_eq!(rig.list(), ["newer"]);
    // "newer" is still what the clipboard holds: announced again, it is not a new copy.
    rig.clipboard.trigger_spurious_change();
    assert_eq!(rig.list(), ["newer"]);
    // An ordinary transfer that is not written changes nothing.
    rig.receive_as("newer", ORDINARY_TEXT, seq);
    assert_eq!(rig.list(), ["newer"]);
}

/// Only content known to be private is passed on as private. What an older Seam sent is passed
/// on as it came, and what a current Seam sent without a mark stays ordinary, with the history
/// on or off: the receiving computer sets its private marks only for a real mark.
#[test]
fn content_copied_again_is_passed_on_with_what_is_known_about_it() {
    for history in [true, false] {
        for (name, expected) in
            [(TEXT, CopyMark::Unknown), (ORDINARY_TEXT, CopyMark::Ordinary), (PRIVATE_TEXT, CopyMark::Private)]
        {
            let mut rig = Rig::new();
            rig.manager.set_history(history);
            rig.receive("line1\nline2", name);
            // The system hands the same text back in its own form: not an echo, a copy made here.
            rig.clipboard.set_external(text("line1\r\nline2"));
            assert_eq!(rig.manager.state.lock().unwrap().local_mark, expected, "{name}, history {history}");
        }
    }
}
