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
    assert!(rig.manager.state.lock().unwrap().local_private);

    // The same password without its mark, here and from the other computer.
    rig.clipboard.set_external(text("more"));
    assert!(!rig.manager.state.lock().unwrap().local_private);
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
    assert!(rig.manager.state.lock().unwrap().local_private);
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
        let ordinary = CopyMark::transfer_name(&content, false).unwrap();
        let private = CopyMark::transfer_name(&content, true).unwrap();
        assert_eq!(CopyMark::of_transfer(ordinary), CopyMark::Ordinary);
        assert_eq!(CopyMark::of_transfer(private), CopyMark::Private);
        assert_eq!(CopyMark::of_transfer(plain), CopyMark::Unknown, "what an older Seam sends");
        assert_eq!(CopyMark::display_name(ordinary), plain);
        assert_eq!(CopyMark::display_name(private), plain);
    }
    assert!(CopyMark::transfer_name(&ClipboardContent::Files { paths: vec![] }, true).is_none());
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
    assert!(
        rig.manager.state.lock().unwrap().local_private,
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
    assert!(
        rig.manager.state.lock().unwrap().local_private,
        "normalized echo of received secret must not be published as ordinary"
    );

    // 3. A locally refused secret copied again without a mark must also stay private on the wire.
    let rig = Rig::new();
    rig.clipboard.set_external_private(text("hunter2"));
    rig.clipboard.set_external(text("other"));
    rig.clipboard.set_external(text("hunter2"));
    assert_eq!(rig.list(), ["other"]);
    assert!(
        rig.manager.state.lock().unwrap().local_private,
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
