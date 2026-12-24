//! The table of drags, two of them wired back to back with queues instead of a network. No
//! bulk lane here: what needs bytes over a link is in `tests/file_drag_e2e.rs`.

use super::*;

type Outbox = Arc<Mutex<VecDeque<Message>>>;

const MIB: u64 = 1024 * 1024;

thread_local! {
    /// How many pictures this thread gave to the decoder.
    pub(super) static DECODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What kind of message this is, for lists of what a computer was sent: the name of the
/// variant, and for a note in a `Motion` (epoch 0, sequence 0) its number.
pub(crate) fn kind_of(message: &Message) -> String {
    match message {
        Message::Motion(m) if m.epoch == 0 && m.seq == 0 => format!("Note({})", m.cum_dx),
        other => format!("{other:?}").split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default().to_string(),
    }
}

/// Work that the table hands to another thread is done within moments.
fn soon(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct FakeDisk {
    free: Option<u64>,
    largest: Option<u64>,
}

impl DiskProbe for FakeDisk {
    fn free_bytes(&self, _: &Path) -> Option<u64> {
        self.free
    }
    fn max_file_bytes(&self, _: &Path) -> Option<u64> {
        self.largest
    }
}

struct Side {
    id: HostId,
    drags: Arc<FileDrags>,
    dir: PathBuf,
    transfers: Arc<TransferTracker>,
}

impl Side {
    fn new(n: u128, limit_mb: u32, on: bool) -> Self {
        let dir = std::env::temp_dir().join(format!("seam-file-drag-{}", Uuid::new_v4()));
        let transfers = Arc::new(TransferTracker::new(broadcast::channel(64).0));
        let drags = FileDrags::new(dir.clone(), Arc::clone(&transfers), limit_mb);
        drags.set_disk_probe(Arc::new(FakeDisk { free: None, largest: None }));
        drags.configure(Some(on), limit_mb);
        Self { id: Uuid::from_u128(n), drags, dir, transfers }
    }

    /// Connect to `peer`; what this side says to it lands in the returned queue.
    fn greet(&self, peer: &Side) -> Outbox {
        let out = Outbox::default();
        let queue = Arc::clone(&out);
        self.drags.greet(
            peer.id,
            Arc::new(move |message| {
                queue.lock().unwrap().push_back(message);
                true
            }),
        );
        out
    }

    /// Hand `message` from `from` to this side, as the engine does.
    fn take(&self, from: HostId, message: Message) {
        match message {
            Message::Motion(motion) => {
                let limit = seam_core::file_drag::limit_from_beacon(&motion).expect("the only motion is the beacon");
                self.drags.heard(from, limit);
            }
            Message::FileDragStart { drag_id, epoch, button, total_bytes, file_count } => {
                self.drags.on_start(from, drag_id, epoch, button, total_bytes, file_count, true);
            }
            other => self.drags.on_message(from, other),
        }
    }

    fn staging_dirs(&self) -> Vec<PathBuf> {
        fs::read_dir(&self.dir)
            .map(|d| d.flatten().map(|e| e.path()).filter(|p| p.is_dir() && name_of(p).starts_with(".seam-incoming-")).collect())
            .unwrap_or_default()
    }
}

impl Drop for Side {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Take the next message out, with the queue unlocked again before it is handled.
fn pop(queue: &Outbox) -> Option<Message> {
    let next = queue.lock().unwrap().pop_front();
    next
}

fn name_of(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

struct Pair {
    a: Side,
    b: Side,
    ab: Outbox,
    ba: Outbox,
}

impl Pair {
    fn new(limit_a: u32, limit_b: u32) -> Self {
        let (a, b) = (Side::new(0xA, limit_a, true), Side::new(0xB, limit_b, true));
        let (ab, ba) = (a.greet(&b), b.greet(&a));
        let pair = Self { a, b, ab, ba };
        pair.pump();
        pair
    }

    fn to_b(&self) -> usize {
        let mut n = 0;
        while let Some(message) = pop(&self.ab) {
            self.b.take(self.a.id, message);
            n += 1;
        }
        n
    }

    fn to_a(&self) -> usize {
        let mut n = 0;
        while let Some(message) = pop(&self.ba) {
            self.a.take(self.b.id, message);
            n += 1;
        }
        n
    }

    fn pump(&self) {
        while self.to_b() + self.to_a() > 0 {}
    }

    /// A begins a drag of `files` in focus `epoch` and says so. Nothing is delivered yet.
    fn begin(&self, epoch: u64, files: &[(&str, u64)]) -> (u64, u64) {
        let drag_id = self.a.drags.begin(self.b.id, epoch, source(files)).expect("begin");
        assert!(self.a.drags.announce(drag_id));
        let transfer_id = self
            .ab
            .lock()
            .unwrap()
            .iter()
            .find_map(|m| match m {
                Message::FileDragOffer { transfer_id, .. } => Some(*transfer_id),
                _ => None,
            })
            .expect("an offer");
        (drag_id, transfer_id)
    }
}

fn source(files: &[(&str, u64)]) -> DragSource {
    DragSource::from_specs(
        files
            .iter()
            .map(|(name, size)| OutboundFileSpec {
                rel_path: name.to_string(),
                is_dir: false,
                size: *size,
                source: Some(OutboundFileSource::Synthetic { len: *size, seed: 7 }),
            })
            .collect(),
    )
}

fn notes(out: &Outbox) -> Vec<(u8, u8)> {
    out.lock()
        .unwrap()
        .iter()
        .filter_map(|m| match m {
            Message::FileDragNote { kind, detail, .. } => Some((*kind, *detail)),
            _ => None,
        })
        .collect()
}

fn header(transfer_id: u64, files: &[(&str, u64)]) -> BulkTransferHeader {
    let total_bytes = files.iter().map(|f| f.1).sum();
    BulkTransferHeader {
        transfer_id,
        seq: 1,
        summary_name: "Dragged files".into(),
        total_bytes,
        payload: BulkPayloadHeader::Files {
            entries: files
                .iter()
                .map(|(name, size)| BulkFileEntry { rel_path: name.to_string(), is_dir: false, size: *size })
                .collect(),
            total_bytes,
        },
    }
}

fn entry(name: &str, size: u64) -> PromisedEntry {
    PromisedEntry { rel_path: name.into(), is_dir: false, size, modified_ms: 0 }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// A real grey PNG of that size, stored without compression: about `w * h` bytes.
pub(crate) fn png(w: u32, h: u32) -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend(data);
        out.extend(&body);
        out.extend(crc32(&body).to_be_bytes());
    }
    let raw = vec![0u8; (h * (w + 1)) as usize];
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    let mut zlib = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65535).peekable();
    while let Some(block) = blocks.next() {
        zlib.push(u8::from(blocks.peek().is_none()));
        zlib.extend((block.len() as u16).to_le_bytes());
        zlib.extend((!(block.len() as u16)).to_le_bytes());
        zlib.extend(block);
    }
    zlib.extend(((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend(w.to_be_bytes());
    ihdr.extend(h.to_be_bytes());
    ihdr.extend([8, 0, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}

// --- The announcement and "off" -----------------------------------------------------------------

#[test]
fn switched_off_says_nothing_and_takes_nothing() {
    let (a, b) = (Side::new(0xA, 100, false), Side::new(0xB, 100, false));
    let (ab, ba) = (a.greet(&b), b.greet(&a));
    assert!(ab.lock().unwrap().is_empty() && ba.lock().unwrap().is_empty(), "no beacon on connect");
    assert!(!a.drags.is_on() && a.drags.limit_bytes_with(b.id).is_none());
    assert!(matches!(a.drags.begin(b.id, 5, source(&[("a.txt", 10)])), Err(DragReason::Off)));

    // Whatever a peer sends, an "off" computer neither answers nor remembers.
    b.drags.on_start(a.id, 77, 5, Button::Left, 10, 1, true);
    b.take(a.id, Message::FileDragOffer { drag_id: 77, transfer_id: DRAG_TRANSFER_BIT | 9, offset: 0, last: true, entries: vec![entry("a.txt", 10)] });
    b.take(a.id, Message::FileDragPicture { drag_id: 77, png: png(8, 8) });
    b.take(a.id, Message::FileDragNote { drag_id: 77, kind: note::SEND, detail: 0 });
    assert!(b.drags.accept(a.id, &header(DRAG_TRANSFER_BIT | 9, &[("a.txt", 10)])).is_err());
    assert!(!b.drags.any() && b.drags.incoming().is_empty() && b.transfers.snapshot().is_empty());
    assert!(ba.lock().unwrap().is_empty());

    // Changing the limit, or saying "off" again, is still silence.
    a.drags.configure(None, 50);
    a.drags.configure(Some(false), 50);
    assert!(ab.lock().unwrap().is_empty());

    // One side on: it announces; the other hears it and stays silent, so nothing can start.
    a.drags.configure(Some(true), 50);
    assert_eq!(ab.lock().unwrap().len(), 1);
    while let Some(m) = pop(&ab) {
        b.take(a.id, m);
    }
    assert!(ba.lock().unwrap().is_empty());
    assert!(matches!(a.drags.begin(b.id, 5, source(&[("a.txt", 10)])), Err(DragReason::Off)));
    assert!(ab.lock().unwrap().is_empty(), "no drag message to a peer without a live beacon");

    // Off again: one zero beacon, because a limit was told on this connection. Then silence.
    a.drags.configure(Some(false), 50);
    let said: Vec<Message> = ab.lock().unwrap().drain(..).collect();
    assert_eq!(said.len(), 1);
    assert!(matches!(&said[0], Message::Motion(m) if seam_core::file_drag::limit_from_beacon(m) == Some(0)));
    a.drags.configure(Some(false), 50);
    assert!(ab.lock().unwrap().is_empty());

    // A new connection while off: nothing at all, the zero beacon included.
    let again = a.greet(&b);
    a.drags.configure(Some(false), 20);
    assert!(again.lock().unwrap().is_empty());
}

#[test]
fn what_a_peer_announced_is_forgotten_on_disconnect() {
    let pair = Pair::new(100, 40);
    assert_eq!(pair.a.drags.limit_bytes_with(pair.b.id), Some((40 * MIB, true)));
    assert_eq!(pair.b.drags.limit_bytes_with(pair.a.id), Some((40 * MIB, false)));
    let (drag_id, _) = pair.begin(5, &[("a.txt", 10)]);
    pair.to_b();
    assert_eq!(pair.b.drags.incoming().len(), 1);

    pair.a.drags.forget(pair.b.id);
    pair.b.drags.forget(pair.a.id);
    assert!(!pair.a.drags.any() && !pair.b.drags.any(), "drags end with the connection");
    assert!(pair.a.drags.limit_bytes_with(pair.b.id).is_none());
    assert!(matches!(pair.a.drags.begin(pair.b.id, 6, source(&[("a.txt", 10)])), Err(DragReason::Off)));
    assert!(!pair.a.drags.withdraw(drag_id, DragReason::Off));

    // Connected again: the limit is announced again, and nothing goes before the peer's is heard.
    let ab = pair.a.greet(&pair.b);
    assert_eq!(ab.lock().unwrap().len(), 1);
    assert!(matches!(pair.a.drags.begin(pair.b.id, 7, source(&[("a.txt", 10)])), Err(DragReason::Off)));
    pair.a.drags.heard(pair.b.id, 40);
    assert!(pair.a.drags.begin(pair.b.id, 7, source(&[("a.txt", 10)])).is_ok());
}

#[test]
fn switching_off_in_the_middle_ends_the_drags_and_then_says_off() {
    let pair = Pair::new(100, 100);
    pair.begin(5, &[("big.bin", 64 * MIB)]);
    pair.pump();
    assert!(pair.a.drags.any() && pair.b.drags.any());
    pair.a.drags.configure(Some(false), 100);
    let said: Vec<Message> = pair.ab.lock().unwrap().iter().cloned().collect();
    assert!(matches!(said[0], Message::FileDragNote { kind: note::WITHDRAWN, .. }), "the note goes while the beacon is live");
    assert!(matches!(&said[1], Message::Motion(m) if seam_core::file_drag::limit_from_beacon(m) == Some(0)));
    assert_eq!(said.len(), 2);
    pair.pump();
    assert!(!pair.a.drags.any() && !pair.b.drags.any());
    assert!(pair.b.drags.limit_bytes_with(pair.a.id).is_none());
}

// --- Limits and the disk ------------------------------------------------------------------------

#[test]
fn the_smaller_limit_of_the_two_computers_counts_on_both() {
    let pair = Pair::new(100, 10);
    assert!(matches!(pair.a.drags.begin(pair.b.id, 5, source(&[("a.bin", 11 * MIB)])), Err(DragReason::Limit)));
    assert!(matches!(pair.a.drags.begin(pair.b.id, 5, source(&[])), Err(DragReason::Unreadable)));
    assert!(pair.ab.lock().unwrap().is_empty());

    // A sender that does not keep to it is refused with the reason.
    pair.b.drags.on_start(pair.a.id, 71, 5, Button::Left, 11 * MIB, 1, true);
    assert_eq!(notes(&pair.ba), vec![(note::REFUSED, DragReason::Limit as u8)]);
    pair.b.drags.on_start(pair.a.id, 72, 6, Button::Left, 10, 0, true);
    pair.b.drags.on_start(pair.a.id, 73, 7, Button::Left, 10, MAX_BULK_FILES_PER_TRANSFER as u32 + 1, true);
    assert_eq!(notes(&pair.ba)[1..], [(note::REFUSED, DragReason::TooMany as u8); 2]);
    assert!(!pair.b.drags.any());

    // Exactly the limit passes.
    pair.begin(8, &[("a.bin", 10 * MIB)]);
    pair.to_b();
    assert!(pair.b.drags.incoming()[0].accepted);
}

#[test]
fn a_full_disk_and_a_fat32_disk_refuse_before_any_byte() {
    let pair = Pair::new(8192, 8192);
    pair.b.drags.set_disk_probe(Arc::new(FakeDisk { free: Some(20 * MIB), largest: None }));
    pair.begin(5, &[("a.bin", 10 * MIB)]);
    pair.to_b();
    assert_eq!(notes(&pair.ba), vec![(note::REFUSED, DragReason::DiskSpace as u8)], "the reserve counts too");
    pair.pump();
    assert!(!pair.a.drags.any() && !pair.b.drags.any());

    pair.b.drags.set_disk_probe(Arc::new(FakeDisk {
        free: Some(u64::MAX),
        largest: Some(crate::clipboard::disk_space::FAT32_MAX_FILE_BYTES),
    }));
    pair.begin(6, &[("small.bin", 10), ("film.mkv", 4096 * MIB)]);
    pair.to_b();
    assert_eq!(notes(&pair.ba), vec![(note::REFUSED, DragReason::FileSystem as u8)]);
    pair.pump();

    // One byte less fits, and a disk that tells nothing is no reason to refuse.
    pair.begin(7, &[("film.mkv", 4096 * MIB - 1)]);
    pair.to_b();
    assert_eq!(notes(&pair.ba), vec![(note::ACCEPTED, 0)], "a large drag is not fetched before the drop");
    assert!(pair.b.staging_dirs().is_empty(), "nothing touched the disk");
}

// --- Forged, replayed, late ---------------------------------------------------------------------

#[test]
fn a_start_that_is_forged_replayed_or_late_is_ignored_without_an_answer() {
    let pair = Pair::new(100, 100);
    let c = Side::new(0xC, 100, true);
    let b = &pair.b.drags;

    // Not from the sender of the current grant, or for another focus: `granted` is false.
    b.on_start(pair.a.id, 71, 5, Button::Left, 10, 1, false);
    // From a computer that announced nothing on a live connection.
    b.on_start(c.id, 72, 5, Button::Left, 10, 1, true);
    // Not a left-button drag, and the number zero.
    b.on_start(pair.a.id, 73, 5, Button::Right, 10, 1, true);
    b.on_start(pair.a.id, 0, 5, Button::Left, 10, 1, true);
    assert!(!b.any() && pair.ba.lock().unwrap().is_empty());

    // The real one.
    b.on_start(pair.a.id, 74, 5, Button::Left, 10, 1, true);
    assert_eq!(b.incoming().len(), 1);
    // A second drag on the same grant, and the same message again.
    b.on_start(pair.a.id, 75, 5, Button::Left, 10, 1, true);
    b.on_start(pair.a.id, 74, 5, Button::Left, 10, 1, true);
    assert_eq!(b.incoming().len(), 1);
    assert_eq!(b.incoming()[0].drag_id, 74);

    // Withdrawn; then replayed, also with a newer grant: a number is never used twice.
    pair.b.take(pair.a.id, Message::FileDragNote { drag_id: 74, kind: note::WITHDRAWN, detail: 0 });
    assert!(!b.any());
    b.on_start(pair.a.id, 74, 5, Button::Left, 10, 1, true);
    b.on_start(pair.a.id, 74, 9, Button::Left, 10, 1, true);
    // An older grant than the last one.
    b.on_start(pair.a.id, 76, 4, Button::Left, 10, 1, true);
    assert!(!b.any() && pair.ba.lock().unwrap().is_empty());
}

#[test]
fn a_drag_that_is_not_dropped_dies_of_age_on_both_computers() {
    let pair = Pair::new(100, 100);
    pair.a.drags.set_lifetime(Duration::from_millis(60));
    pair.b.drags.set_lifetime(Duration::from_millis(60));
    let (drag_id, transfer_id) = pair.begin(5, &[("big.bin", 64 * MIB)]);
    pair.pump();
    assert!(pair.a.drags.outgoing()[0].accepted && pair.b.drags.incoming()[0].accepted);
    std::thread::sleep(Duration::from_millis(90));

    // Late: the drop finds nothing, the bytes are refused, a request is not served.
    assert!(!pair.b.drags.dropped_here(5));
    assert!(pair.b.drags.accept(pair.a.id, &header(transfer_id, &[("big.bin", 64 * MIB)])).is_err());
    pair.a.take(pair.b.id, Message::FileDragNote { drag_id, kind: note::SEND, detail: 0 });
    assert!(!pair.a.drags.any() && !pair.b.drags.any());
    assert!(pair.ab.lock().unwrap().is_empty() && pair.ba.lock().unwrap().is_empty(), "no message: both run the same clock");
    assert!(pair.a.transfers.snapshot().iter().all(|t| t.state == TransferState::Cancelled));
}

#[test]
fn only_the_computer_a_drag_went_to_can_ask_for_it_or_end_it() {
    let pair = Pair::new(100, 100);
    let c = Side::new(0xC, 100, true);
    let ac = pair.a.greet(&c);
    pair.a.drags.heard(c.id, 100);
    ac.lock().unwrap().clear();
    let (drag_id, _) = pair.begin(5, &[("big.bin", 64 * MIB)]);
    pair.pump();

    for kind in [note::SEND, note::ACCEPTED, note::DROPPED, note::DONE, note::CANCELLED, note::REFUSED, note::FAILED, 99] {
        pair.a.take(c.id, Message::FileDragNote { drag_id, kind, detail: 0 });
    }
    let drag = pair.a.drags.outgoing();
    assert_eq!(drag.len(), 1, "another computer's notes change nothing");
    assert!(!drag[0].dropped);
    assert!(ac.lock().unwrap().is_empty());

    // And the sender of a drag cannot be told about it by a third computer on the other side.
    pair.b.take(c.id, Message::FileDragNote { drag_id, kind: note::WITHDRAWN, detail: 0 });
    assert_eq!(pair.b.drags.incoming().len(), 1);
}

#[test]
fn bytes_come_only_for_an_accepted_drag_that_asked_and_only_once() {
    let pair = Pair::new(100, 100);
    let files = [("big.bin", 64 * MIB)];

    // No drag at all.
    assert!(pair.b.drags.accept(pair.a.id, &header(DRAG_TRANSFER_BIT | 5, &files)).is_err());

    // Accepted, but large and not dropped: the bytes were not asked for.
    let (_, transfer_id) = pair.begin(5, &files);
    pair.to_b();
    assert_eq!(notes(&pair.ba), vec![(note::ACCEPTED, 0)]);
    assert!(pair.b.drags.accept(pair.a.id, &header(transfer_id, &files)).is_err());
    // Not from another computer, and not under another number.
    assert!(pair.b.drags.accept(Uuid::from_u128(0xC), &header(transfer_id, &files)).is_err());
    assert!(pair.b.drags.accept(pair.a.id, &header(transfer_id ^ 1, &files)).is_err());
    // Text or a picture never rides on a drag's number.
    let mut text = header(transfer_id, &files);
    text.payload = BulkPayloadHeader::InlineText { plain_len: 4, html_len: 0 };
    assert!(pair.b.drags.accept(pair.a.id, &text).is_err());
    assert!(pair.b.staging_dirs().is_empty());

    // Dropped: asked for, once.
    assert!(pair.b.drags.dropped_here(5));
    assert!(!pair.b.drags.dropped_here(5), "one drop per drag");
    assert_eq!(notes(&pair.ba)[1..], [(note::DROPPED, 1), (note::SEND, 0)]);
    let receiver = pair.b.drags.accept(pair.a.id, &header(transfer_id, &files)).expect("the one transfer").expect("a receiver");
    assert!(pair.b.drags.accept(pair.a.id, &header(transfer_id, &files)).is_err(), "served already");
    assert_eq!(pair.b.staging_dirs().len(), 1);
    drop(receiver);
    assert!(pair.b.staging_dirs().is_empty(), "a broken stream leaves nothing behind");
}

#[test]
fn more_files_or_bytes_than_announced_end_the_drag() {
    for wrong in [
        vec![("a.txt", 10u64), ("b.txt", 20), ("c.exe", 1)],
        vec![("a.txt", 10), ("b.txt", 21)],
        vec![("a.txt", 10), ("B.txt", 20)],
        vec![("a.txt", 10)],
    ] {
        let pair = Pair::new(100, 100);
        let (_, transfer_id) = pair.begin(5, &[("a.txt", 10), ("b.txt", 20)]);
        pair.to_b();
        assert_eq!(notes(&pair.ba), vec![(note::ACCEPTED, 0), (note::SEND, 0)]);
        assert!(pair.b.drags.accept(pair.a.id, &header(transfer_id, &wrong)).is_err());
        assert_eq!(notes(&pair.ba)[2..], [(note::FAILED, DragReason::Changed as u8)]);
        assert!(!pair.b.drags.any() && pair.b.staging_dirs().is_empty());
        pair.pump();
        assert!(!pair.a.drags.any());
    }

    // A header whose own total is not the sum that was announced.
    let pair = Pair::new(100, 100);
    let (_, transfer_id) = pair.begin(5, &[("a.txt", 10)]);
    pair.to_b();
    let mut lying = header(transfer_id, &[("a.txt", 10)]);
    lying.total_bytes = 11;
    assert!(pair.b.drags.accept(pair.a.id, &lying).is_err());
}

#[test]
fn a_list_that_is_not_what_the_start_announced_is_refused() {
    let offer = |drag_id, entries: Vec<PromisedEntry>| Message::FileDragOffer {
        drag_id,
        transfer_id: DRAG_TRANSFER_BIT | drag_id,
        offset: 0,
        last: true,
        entries,
    };
    let folder = PromisedEntry { rel_path: "d".into(), is_dir: true, size: 0, modified_ms: 0 };
    let cases: Vec<Vec<PromisedEntry>> = vec![
        // Other sizes, another count.
        vec![entry("a.txt", 31)],
        vec![entry("a.txt", 10), entry("b.txt", 20)],
        // Out of the folder, by every spelling.
        vec![entry("../a.txt", 30)],
        vec![folder.clone(), entry("d/../../a.txt", 30)],
        vec![entry("/a.txt", 30)],
        vec![entry("C:\\a.txt", 30)],
        vec![entry("d\\..\\a.txt", 30)],
        // A file inside a folder that was not listed, and the same name twice.
        vec![entry("d/a.txt", 30)],
        vec![entry("a.txt", 15), entry("A.TXT", 15)],
    ];
    let pair = Pair::new(100, 100);
    for (n, entries) in cases.into_iter().enumerate() {
        let (drag_id, epoch) = (100 + n as u64, 5 + n as u64);
        let count = entries.iter().filter(|e| !e.is_dir).count() as u32;
        // The start says 30 bytes in one file.
        pair.b.drags.on_start(pair.a.id, drag_id, epoch, Button::Left, 30, 1, true);
        pair.b.take(pair.a.id, offer(drag_id, entries));
        assert_eq!(
            notes(&pair.ba).last(),
            Some(&(note::REFUSED, DragReason::Changed as u8)),
            "case {n} with {count} files"
        );
        assert!(!pair.b.drags.any() && pair.b.transfers.snapshot().is_empty(), "case {n}");
    }
    assert!(!pair.b.dir.exists(), "nothing was written anywhere");

    // A list under a number without the drag bit, or with no start, waits for nothing.
    pair.b.take(
        pair.a.id,
        Message::FileDragOffer { drag_id: 900, transfer_id: 900, offset: 0, last: true, entries: vec![entry("a.txt", 30)] },
    );
    pair.b.drags.on_start(pair.a.id, 900, 90, Button::Left, 30, 1, true);
    assert!(!pair.b.drags.incoming()[0].accepted);
}

#[test]
fn a_list_in_parts_must_come_in_order_and_whole() {
    let pair = Pair::new(100, 100);
    let part = |offset, last, name: &str| Message::FileDragOffer {
        drag_id: 50,
        transfer_id: DRAG_TRANSFER_BIT | 50,
        offset,
        last,
        entries: vec![entry(name, 10)],
    };
    // The list may be here before the start: it travels on another path.
    pair.b.take(pair.a.id, part(0, false, "a.txt"));
    pair.b.take(pair.a.id, part(1, true, "b.txt"));
    assert!(!pair.b.drags.any());
    pair.b.drags.on_start(pair.a.id, 50, 5, Button::Left, 20, 2, true);
    soon("the drag is taken", || pair.b.drags.incoming()[0].accepted);
    // More parts after the whole list change nothing.
    pair.b.take(pair.a.id, part(2, true, "c.txt"));
    assert_eq!(pair.b.drags.incoming().len(), 1);

    // A part that skips ahead breaks its drag.
    pair.b.drags.on_start(pair.a.id, 51, 6, Button::Left, 20, 2, true);
    let skip = Message::FileDragOffer {
        drag_id: 51,
        transfer_id: DRAG_TRANSFER_BIT | 51,
        offset: 0,
        last: false,
        entries: vec![entry("a.txt", 10)],
    };
    pair.b.take(pair.a.id, skip);
    pair.b.take(
        pair.a.id,
        Message::FileDragOffer { drag_id: 51, transfer_id: DRAG_TRANSFER_BIT | 51, offset: 5, last: true, entries: vec![entry("b.txt", 10)] },
    );
    assert_eq!(notes(&pair.ba).last(), Some(&(note::REFUSED, DragReason::Changed as u8)));
    assert!(pair.b.drags.incoming().iter().all(|d| d.drag_id != 51));
}

#[test]
fn the_picture_is_small_in_bytes_and_in_pixels_or_it_is_dropped() {
    // The size is read from the header: a liar is refused before anything is decoded.
    let mut liar = png(8, 8);
    liar[16..20].copy_from_slice(&40_000u32.to_be_bytes());
    assert_eq!(png_size(&liar), Some((40_000, 8)));
    assert_eq!(png_size(&png(288, 192)[..24]), Some((288, 192)), "24 bytes are enough to know");
    assert!(!valid_picture(&liar));
    let mut garbage = png(8, 8)[..24].to_vec();
    garbage.extend([0xAB; 64]);
    assert!(!valid_picture(&garbage), "a good header with nothing behind it");

    let small = png(64, 64);
    let wide = png(289, 10);
    let tall = png(10, 193);
    let heavy = png(288, 192);
    assert!(heavy.len() > MAX_FILE_DRAG_PICTURE_BYTES && small.len() < 8 * 1024);
    assert!(valid_picture(&small) && valid_picture(&png(288, 20)));
    assert!(!valid_picture(&wide) && !valid_picture(&tall) && !valid_picture(&heavy));
    assert!(!valid_picture(b"") && !valid_picture(b"not a picture at all, not even close"));

    let pair = Pair::new(100, 100);
    let (drag_id, _) = pair.begin(5, &[("a.txt", 10)]);
    pair.to_b();
    for bad in [wide, tall, heavy.clone(), liar, garbage] {
        pair.b.take(pair.a.id, Message::FileDragPicture { drag_id, png: bad });
        assert!(pair.b.drags.incoming()[0].picture.is_none());
    }
    // Not for a drag of another computer.
    pair.b.take(Uuid::from_u128(0xC), Message::FileDragPicture { drag_id, png: small.clone() });
    assert!(pair.b.drags.incoming()[0].picture.is_none());
    pair.b.take(pair.a.id, Message::FileDragPicture { drag_id, png: small.clone() });
    assert_eq!(pair.b.drags.incoming()[0].picture.as_deref(), Some(&small));

    // The sender does not send one that is too large either.
    assert!(!pair.a.drags.set_picture(drag_id, heavy));
    assert!(pair.a.drags.set_picture(drag_id, small));
}

#[test]
fn starts_lists_and_pictures_of_one_peer_are_rate_limited() {
    let pair = Pair::new(100, 100);
    for n in 0..MAX_OFFERS_PER_WINDOW as u64 + 10 {
        pair.b.drags.on_start(pair.a.id, 1000 + n, 5 + n, Button::Left, 10, 1, true);
    }
    // Each new grant ends the drag before it: one is live, and the last ten were not even read.
    let live = pair.b.drags.incoming();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].drag_id, 1000 + MAX_OFFERS_PER_WINDOW as u64 - 1);
    // The budget is spent for lists and pictures too.
    let drag_id = live[0].drag_id;
    pair.b.take(
        pair.a.id,
        Message::FileDragOffer { drag_id, transfer_id: DRAG_TRANSFER_BIT | 1, offset: 0, last: true, entries: vec![entry("a.txt", 10)] },
    );
    pair.b.take(pair.a.id, Message::FileDragPicture { drag_id, png: png(8, 8) });
    let drag = &pair.b.drags.incoming()[0];
    assert!(!drag.accepted && drag.picture.is_none());
    assert!(pair.ba.lock().unwrap().is_empty());
    // Another computer has its own budget.
    let c = Side::new(0xC, 100, true);
    let _bc = pair.b.greet(&c);
    pair.b.drags.heard(c.id, 100);
    pair.b.drags.on_start(c.id, 5000, 500, Button::Left, 10, 1, true);
    assert_eq!(pair.b.drags.incoming().len(), 2);
}

// --- Staging, the drop and the origin mark ------------------------------------------------------

/// Feed `receiver` the files of `files`, each filled with its first letter.
fn stream(mut receiver: Box<dyn BulkFileReceiver>, files: &[(&str, u64)]) -> Result<(), String> {
    for (n, (name, size)) in files.iter().enumerate() {
        let bytes = vec![name.as_bytes()[0]; *size as usize];
        receiver.begin_entry(n, &BulkFileEntry { rel_path: name.to_string(), is_dir: false, size: *size })?;
        receiver.write_chunk(&bytes)?;
        receiver.finish_entry(n, *blake3::hash(&bytes).as_bytes())?;
    }
    receiver.commit()
}

#[test]
fn files_wait_in_staging_for_the_drop_and_a_program_is_marked_before_it_has_its_name() {
    let pair = Pair::new(100, 100);
    let files = [("tool.exe", 2048u64), ("notes.txt", 100)];
    let (_, transfer_id) = pair.begin(5, &files);
    pair.to_b();
    let mut receiver = pair.b.drags.accept(pair.a.id, &header(transfer_id, &files)).unwrap().unwrap();
    let staging = pair.b.staging_dirs().pop().expect("a staging folder");

    receiver.begin_entry(0, &BulkFileEntry { rel_path: "tool.exe".into(), is_dir: false, size: 2048 }).unwrap();
    assert!(!pair.b.dir.join("tool.exe").exists());
    // Marked while it is still empty and unnamed. Run on Windows; elsewhere type-checked.
    #[cfg(windows)]
    assert_eq!(
        seam_clipboard::origin::origin_mark(&staging.join("tool.exe")).as_deref(),
        Some(seam_clipboard::origin::ZONE_IDENTIFIER_TEXT)
    );
    receiver.write_chunk(&[b't'; 2048]).unwrap();
    receiver.finish_entry(0, *blake3::hash(&[b't'; 2048]).as_bytes()).unwrap();
    receiver.begin_entry(1, &BulkFileEntry { rel_path: "notes.txt".into(), is_dir: false, size: 100 }).unwrap();
    receiver.write_chunk(&[b'n'; 100]).unwrap();
    receiver.finish_entry(1, *blake3::hash(&[b'n'; 100]).as_bytes()).unwrap();
    receiver.commit().unwrap();

    // Whole, verified, and still not in the folder: the hand has not let go.
    assert!(staging.join("tool.exe").exists() && !pair.b.dir.join("tool.exe").exists());
    assert!(notes(&pair.ba).iter().all(|n| n.0 != note::DONE));

    assert!(pair.b.drags.dropped_here(5));
    soon("the files are moved in", || !pair.b.drags.any());
    assert_eq!(fs::read(pair.b.dir.join("tool.exe")).unwrap(), vec![b't'; 2048]);
    assert_eq!(fs::read(pair.b.dir.join("notes.txt")).unwrap(), vec![b'n'; 100]);
    assert!(!staging.exists() && !pair.b.drags.any());
    #[cfg(windows)]
    {
        use seam_clipboard::origin::{origin_mark, ZONE_IDENTIFIER_TEXT};
        assert_eq!(origin_mark(&pair.b.dir.join("tool.exe")).as_deref(), Some(ZONE_IDENTIFIER_TEXT));
        assert_eq!(origin_mark(&pair.b.dir.join("notes.txt")), None, "a document is not marked");
    }
    assert_eq!(notes(&pair.ba).last(), Some(&(note::DONE, 1)));
    assert!(pair.b.transfers.snapshot().iter().all(|t| t.state == TransferState::Done));
    // The sender hears "done" and its side of the drag ends the same way.
    let done = pair.ba.lock().unwrap().pop_back().unwrap();
    pair.a.take(pair.b.id, done);
    assert!(!pair.a.drags.any());
    assert!(pair.a.transfers.snapshot().iter().all(|t| t.state == TransferState::Done));
}

#[test]
fn a_drop_before_the_bytes_are_whole_commits_when_they_are() {
    let pair = Pair::new(100, 100);
    let files = [("a.txt", 10u64)];
    let (_, transfer_id) = pair.begin(5, &files);
    pair.to_b();
    let receiver = pair.b.drags.accept(pair.a.id, &header(transfer_id, &files)).unwrap().unwrap();
    assert!(pair.b.drags.dropped_here(5));
    assert!(!pair.b.dir.join("a.txt").exists());
    stream(receiver, &files).unwrap();
    assert_eq!(fs::read(pair.b.dir.join("a.txt")).unwrap(), vec![b'a'; 10]);
    assert!(pair.b.staging_dirs().is_empty() && !pair.b.drags.any());
}

#[test]
fn a_drag_that_ends_before_the_drop_leaves_no_file_and_no_folder() {
    type End = fn(&Pair, u64);
    let ends: [(&str, End); 5] = [
        ("the sender withdraws", |p, id| assert!(p.a.drags.withdraw(id, DragReason::Off))),
        ("the receiver cancels", |p, id| assert!(p.b.drags.cancel_incoming(id))),
        ("the cursor leaves", |p, _| {
            p.a.drags.focus_moved(p.a.id, p.a.id);
            p.b.drags.focus_moved(p.b.id, p.a.id);
        }),
        ("the user cancels all transfers", |p, _| p.b.drags.cancel_ui(None)),
        ("the link ends", |p, _| {
            p.a.drags.peer_gone(p.b.id);
            p.b.drags.peer_gone(p.a.id);
        }),
    ];
    for (what, end) in ends {
        let pair = Pair::new(100, 100);
        let files = [("a.txt", 10u64)];
        let (drag_id, transfer_id) = pair.begin(5, &files);
        pair.to_b();
        let receiver = pair.b.drags.accept(pair.a.id, &header(transfer_id, &files)).unwrap().unwrap();
        stream(receiver, &files).unwrap();
        assert_eq!(pair.b.staging_dirs().len(), 1, "{what}");
        pair.ba.lock().unwrap().clear();

        end(&pair, drag_id);
        pair.pump();
        assert!(!pair.a.drags.any() && !pair.b.drags.any(), "{what}");
        assert!(pair.b.staging_dirs().is_empty() && !pair.b.dir.join("a.txt").exists(), "{what}");
        assert!(!pair.b.drags.dropped_here(5), "{what}");
        assert!(pair.b.transfers.snapshot().iter().all(|t| t.state == TransferState::Cancelled), "{what}");
    }

    // A stream that is cancelled while it runs cannot stage what it has.
    let pair = Pair::new(100, 100);
    let files = [("a.txt", 10u64)];
    let (drag_id, transfer_id) = pair.begin(5, &files);
    pair.to_b();
    let receiver = pair.b.drags.accept(pair.a.id, &header(transfer_id, &files)).unwrap().unwrap();
    let cancel = pair.b.drags.inbound_cancel(pair.a.id, transfer_id);
    assert!(!cancel.is_cancelled());
    assert!(pair.b.drags.cancel_incoming(drag_id));
    assert!(cancel.is_cancelled());
    assert!(stream(receiver, &files).is_err());
    assert!(pair.b.staging_dirs().is_empty() && !pair.b.dir.join("a.txt").exists());
    assert!(pair.b.drags.inbound_cancel(pair.a.id, transfer_id).is_cancelled(), "a drag that is gone stops its stream");
}

#[test]
fn the_cursor_moving_on_keeps_a_dropped_drag_and_ends_one_still_in_the_hand() {
    let pair = Pair::new(100, 100);
    pair.begin(5, &[("big.bin", 64 * MIB)]);
    pair.pump();
    // The change of focus of the crossing itself, heard late, ends nothing.
    pair.a.drags.focus_moved(pair.a.id, pair.b.id);
    pair.b.drags.focus_moved(pair.b.id, pair.b.id);
    assert!(pair.a.drags.any() && pair.b.drags.any());
    assert!(pair.b.drags.dropped_here(5));
    let dropped = pair.ba.lock().unwrap().pop_front().unwrap();
    assert!(matches!(dropped, Message::FileDragNote { kind: note::DROPPED, .. }));
    pair.a.take(pair.b.id, dropped);
    assert!(pair.a.drags.outgoing()[0].dropped);
    pair.a.drags.focus_moved(pair.a.id, pair.a.id);
    assert!(pair.a.drags.any(), "the copy goes on after the cursor has left");
    // No bulk lane in this test: the request cannot be served, and the drag fails with a word.
    pair.to_a();
    assert_eq!(notes(&pair.ab), vec![(note::WITHDRAWN, DragReason::Link as u8)]);
    assert!(!pair.a.drags.any());

    let pair = Pair::new(100, 100);
    pair.begin(5, &[("big.bin", 64 * MIB)]);
    pair.to_b();
    assert!(pair.b.drags.dropped_here(5));
    pair.b.drags.focus_moved(pair.b.id, pair.a.id);
    assert!(pair.b.drags.any(), "the copy goes on after the cursor has left");
}

#[test]
fn a_new_drag_from_here_ends_the_one_that_was_never_dropped() {
    let pair = Pair::new(100, 100);
    let (first, _) = pair.begin(5, &[("a.txt", 10)]);
    pair.to_b();
    let (second, _) = pair.begin(6, &[("b.txt", 10)]);
    assert_ne!(first, second);
    assert_eq!(pair.a.drags.outgoing().len(), 1);
    pair.to_b();
    let live = pair.b.drags.incoming();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].drag_id, second);
}

// --- Sources and logs ---------------------------------------------------------------------------

#[test]
fn a_source_from_paths_lists_real_files_and_never_follows_a_link() {
    let dir = std::env::temp_dir().join(format!("seam-file-drag-src-{}", Uuid::new_v4()));
    fs::create_dir_all(dir.join("folder")).unwrap();
    fs::write(dir.join("folder/in.txt"), b"12345").unwrap();
    fs::write(dir.join("top.txt"), b"123").unwrap();
    let outside = std::env::temp_dir().join(format!("seam-file-drag-outside-{}", Uuid::new_v4()));
    fs::write(&outside, b"not to be sent").unwrap();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, dir.join("folder/link.txt")).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&outside, dir.join("folder/link.txt")).is_ok();

    let source = DragSource::from_paths(&[dir.join("folder"), dir.join("top.txt")], MIB).unwrap();
    assert_eq!((source.file_count(), source.total_bytes()), (2, 8));
    assert!(source.entries.iter().all(|e| !e.rel_path.contains("link")));
    if !linked {
        // This account may not make links (Windows without developer mode): say so.
        eprintln!("note: no symlink could be created here; the link half of this test did not run");
    }
    assert!(matches!(DragSource::from_paths(&[dir.join("top.txt")], 2), Err(DragReason::Limit)));
    assert!(matches!(DragSource::from_paths(&[dir.join("missing")], MIB), Err(DragReason::Unreadable)));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_file(&outside);
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn no_file_name_reaches_the_log_whatever_happens_to_a_drag() {
    const NAME: &str = "quarterly-salaries";
    let log = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt().with_max_level(tracing::Level::TRACE).with_writer(log.clone()).finish();
    tracing::subscriber::with_default(subscriber, || {
        let program = format!("{NAME}.exe");
        let files = [(program.as_str(), 10u64)];
        // Accepted, received, dropped, done.
        let pair = Pair::new(100, 100);
        let (_, transfer_id) = pair.begin(5, &files);
        pair.to_b();
        let receiver = pair.b.drags.accept(pair.a.id, &header(transfer_id, &files)).unwrap().unwrap();
        stream(receiver, &files).unwrap();
        assert!(pair.b.drags.dropped_here(5));
        soon("the files are moved in", || !pair.b.drags.any());
        pair.pump();
        // Refused for its names, for the disk, for a changed list; rate-limited; forged.
        pair.b.drags.on_start(pair.a.id, 60, 6, Button::Left, 10, 1, true);
        let escape = entry(&format!("../{NAME}.exe"), 10);
        pair.b.take(
            pair.a.id,
            Message::FileDragOffer { drag_id: 60, transfer_id: DRAG_TRANSFER_BIT | 60, offset: 0, last: true, entries: vec![escape] },
        );
        pair.b.drags.set_disk_probe(Arc::new(FakeDisk { free: Some(0), largest: None }));
        pair.begin(7, &files);
        pair.pump();
        pair.b.drags.set_disk_probe(Arc::new(FakeDisk { free: None, largest: None }));
        let (_, transfer_id) = pair.begin(8, &files);
        pair.to_b();
        let other = format!("{NAME}-2.exe");
        assert!(pair.b.drags.accept(pair.a.id, &header(transfer_id, &[(other.as_str(), 10)])).is_err());
        pair.b.drags.on_start(pair.a.id, 61, 9, Button::Left, 10, 1, false);
        for n in 0..40 {
            pair.b.take(
                pair.a.id,
                Message::FileDragOffer { drag_id: 62, transfer_id: DRAG_TRANSFER_BIT | 62, offset: 0, last: n == 39, entries: vec![entry(&program, 10)] },
            );
        }
        tracing::info!(offer = ?Message::FileDragOffer { drag_id: 1, transfer_id: 2, offset: 0, last: true, entries: vec![entry(&program, 10)] }, "a message in a log");
        tracing::info!(drags = ?pair.a.drags.outgoing(), incoming = ?pair.b.drags.incoming(), "the table in a log");
    });
    let text = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    assert!(text.contains("a message in a log"), "the log was captured");
    assert!(text.contains("rate-limiting"), "and the table wrote to it");
    assert!(!text.contains(NAME), "a file name in the log:\n{text}");
}

// --- Disk checks, deadlines and late drops ------------------------------------------------------

/// A disk that notes which thread asked it.
struct WatchedDisk(Mutex<Vec<std::thread::ThreadId>>);

impl DiskProbe for WatchedDisk {
    fn free_bytes(&self, _: &Path) -> Option<u64> {
        self.0.lock().unwrap().push(std::thread::current().id());
        None
    }
    fn max_file_bytes(&self, _: &Path) -> Option<u64> {
        None
    }
}

#[test]
fn what_runs_on_the_inject_thread_never_asks_a_disk_even_without_a_bulk_lane() {
    let pair = Pair::new(100, 100);
    let disk = Arc::new(WatchedDisk(Mutex::default()));
    pair.b.drags.set_disk_probe(disk.clone());
    // The list is here first, so the start is what completes the drag: it comes on the inject
    // thread, which is this thread in the test.
    pair.b.take(
        pair.a.id,
        Message::FileDragOffer { drag_id: 50, transfer_id: DRAG_TRANSFER_BIT | 50, offset: 0, last: true, entries: vec![entry("a.txt", 10)] },
    );
    pair.b.drags.on_start(pair.a.id, 50, 5, Button::Left, 10, 1, true);
    soon("the drag is taken", || pair.b.drags.incoming().first().is_some_and(|d| d.accepted));
    let asked = disk.0.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_ne!(asked[0], std::thread::current().id(), "the disk was asked on the thread that brought the start");

    // The same for the drop: the files are moved in by another thread.
    let files = [("a.txt", 10u64)];
    let receiver = pair.b.drags.accept(pair.a.id, &header(DRAG_TRANSFER_BIT | 50, &files)).unwrap().unwrap();
    stream(receiver, &files).unwrap();
    assert!(pair.b.drags.dropped_here(5));
    soon("the files are moved in", || pair.b.dir.join("a.txt").exists() && !pair.b.drags.any());
}

#[test]
fn a_drop_must_be_followed_by_its_bytes_and_none_go_before_the_drag_is_accepted() {
    // "Dropped" before "accepted": believed, and it has only the short deadline to live.
    let pair = Pair::new(100, 100);
    pair.a.drags.set_drop_deadline(Duration::from_millis(80));
    let (drag_id, _) = pair.begin(5, &[("big.bin", 64 * MIB)]);
    pair.a.take(pair.b.id, Message::FileDragNote { drag_id, kind: note::DROPPED, detail: 1 });
    assert!(pair.a.drags.outgoing()[0].dropped);
    // It is not served on a request that comes before the acceptance.
    pair.a.take(pair.b.id, Message::FileDragNote { drag_id, kind: note::SEND, detail: 0 });
    assert_eq!(pair.a.drags.outgoing().len(), 1);
    assert!(notes(&pair.ab).is_empty());
    // So it ends at the deadline.
    std::thread::sleep(Duration::from_millis(110));
    pair.a.take(pair.b.id, Message::FileDragNote { drag_id, kind: 99, detail: 0 });
    assert!(!pair.a.drags.any());

    // Accepted and dropped, and then no request: the sender does not keep it open.
    let pair = Pair::new(100, 100);
    pair.a.drags.set_drop_deadline(Duration::from_millis(80));
    let (drag_id, _) = pair.begin(5, &[("big.bin", 64 * MIB)]);
    pair.to_b();
    let accepted = pop(&pair.ba).unwrap();
    assert!(matches!(accepted, Message::FileDragNote { kind: note::ACCEPTED, .. }));
    pair.a.take(pair.b.id, accepted);
    pair.a.take(pair.b.id, Message::FileDragNote { drag_id, kind: note::DROPPED, detail: 1 });
    assert!(pair.a.drags.outgoing()[0].dropped);
    // Neither the cursor going away nor a new drag ends a dropped one; the clock does.
    pair.a.drags.focus_moved(pair.a.id, pair.a.id);
    assert!(pair.a.drags.any());
    std::thread::sleep(Duration::from_millis(110));
    pair.a.take(pair.b.id, Message::FileDragNote { drag_id, kind: 99, detail: 0 });
    assert!(!pair.a.drags.any(), "a drop without a request must not stay open");
    assert_eq!(notes(&pair.ab), vec![(note::WITHDRAWN, DragReason::Link as u8)]);
    // A request that comes after that is for nothing.
    pair.a.take(pair.b.id, Message::FileDragNote { drag_id, kind: note::SEND, detail: 0 });
    assert!(!pair.a.drags.any() && pair.a.transfers.snapshot().iter().all(|t| t.state == TransferState::Failed));

    // The receiver: dropped, asked, and no bytes come.
    let pair = Pair::new(100, 100);
    pair.b.drags.set_drop_deadline(Duration::from_millis(80));
    let (_, transfer_id) = pair.begin(5, &[("big.bin", 64 * MIB)]);
    pair.to_b();
    assert!(pair.b.drags.dropped_here(5));
    pair.b.drags.focus_moved(pair.b.id, pair.a.id);
    assert!(pair.b.drags.any());
    std::thread::sleep(Duration::from_millis(110));
    assert!(pair.b.drags.accept(pair.a.id, &header(transfer_id, &[("big.bin", 64 * MIB)])).is_err(), "too late");
    assert!(!pair.b.drags.any());
    assert_eq!(notes(&pair.ba).last(), Some(&(note::FAILED, DragReason::Link as u8)));
    assert!(pair.b.transfers.snapshot().iter().all(|t| t.state == TransferState::Failed));

    // Bytes that are under way are not cut off by that clock.
    let pair = Pair::new(100, 100);
    pair.b.drags.set_drop_deadline(Duration::from_millis(60));
    let files = [("big.bin", 64 * MIB)];
    let (_, transfer_id) = pair.begin(5, &files);
    pair.to_b();
    assert!(pair.b.drags.dropped_here(5));
    let _receiver = pair.b.drags.accept(pair.a.id, &header(transfer_id, &files)).unwrap().unwrap();
    std::thread::sleep(Duration::from_millis(90));
    pair.b.take(pair.a.id, Message::FileDragNote { drag_id: 1, kind: 99, detail: 0 });
    assert!(pair.b.drags.any());
}

/// The hand lets go on the other computer before that one has looked at the list: the sender
/// must still learn of the drop, or the cursor going home would end the copy.
#[test]
fn a_drop_before_the_drag_is_accepted_still_protects_its_copy() {
    let pair = Pair::new(100, 100);
    let drag_id = pair.a.drags.begin(pair.b.id, 5, source(&[("big.bin", 64 * MIB)])).unwrap();
    // Only the start has arrived.
    let Some(Message::FileDragStart { epoch, button, total_bytes, file_count, .. }) = pop(&pair.ab) else {
        panic!("a start");
    };
    pair.b.drags.on_start(pair.a.id, drag_id, epoch, button, total_bytes, file_count, true);
    assert!(pair.b.drags.dropped_here(5));
    let dropped = pop(&pair.ba).unwrap();
    assert!(matches!(dropped, Message::FileDragNote { kind: note::DROPPED, .. }));
    pair.a.take(pair.b.id, dropped);
    // The cursor is home before the other computer has answered.
    pair.a.drags.focus_moved(pair.a.id, pair.a.id);
    assert!(pair.a.drags.outgoing().iter().any(|d| d.drag_id == drag_id && d.dropped), "the drop was lost");

    assert!(pair.a.drags.announce(drag_id));
    pair.to_b();
    assert_eq!(notes(&pair.ba), vec![(note::ACCEPTED, 0), (note::SEND, 0)], "asked for at once");
    let accepted = pop(&pair.ba).unwrap();
    pair.a.take(pair.b.id, accepted);
    pair.a.drags.focus_moved(pair.a.id, pair.a.id);
    assert!(pair.a.drags.outgoing().iter().any(|d| d.accepted && d.dropped));
}

/// A small drag is sent at once and may stay in the hand for long. The wait for "done" starts
/// at the drop, not when the bytes went out.
#[test]
fn the_wait_for_done_starts_no_earlier_than_the_drop() {
    let pair = Pair::new(100, 100);
    pair.begin(5, &[("a.txt", 10)]);
    let (lifetime, deadline) = (Duration::from_secs(600), Duration::from_secs(30));
    pair.a.drags.with(|inner| {
        let drag = inner.outgoing.values_mut().next().unwrap();
        let sent = drag.born + Duration::from_secs(1);
        let dropped = drag.born + Duration::from_secs(599);
        (drag.state, drag.accepted, drag.sent, drag.dropped) = (OutState::Sent, true, Some(sent), Some(dropped));
        assert!(!drag.stale(sent + lifetime, lifetime, deadline), "ended while the files were being moved in");
        assert!(drag.stale(dropped + lifetime, lifetime, deadline));
    });
}

#[test]
fn the_table_holds_only_a_few_drags_of_one_peer() {
    let pair = Pair::new(100, 100);
    let big = [("big.bin", 64 * MIB)];
    // Each is accepted and dropped, so the next drag does not end it; no bulk lane serves them.
    for n in 0..MAX_DRAGS_PER_PEER as u64 {
        pair.begin(5 + n, &big);
        pair.to_b();
        let accepted = pop(&pair.ba).unwrap();
        pair.a.take(pair.b.id, accepted);
        assert!(pair.b.drags.dropped_here(5 + n));
        let dropped = pop(&pair.ba).unwrap();
        pair.a.take(pair.b.id, dropped);
        pair.ba.lock().unwrap().clear();
    }
    assert_eq!(pair.a.drags.outgoing().len(), MAX_DRAGS_PER_PEER);
    assert_eq!(pair.b.drags.incoming().len(), MAX_DRAGS_PER_PEER);
    // One more from here is not begun, and nothing is sent for it.
    assert!(matches!(pair.a.drags.begin(pair.b.id, 50, source(&big)), Err(DragReason::TooMany)));
    assert!(pair.ab.lock().unwrap().is_empty());
    // One more from a sender that does not count is refused with a word.
    pair.b.drags.on_start(pair.a.id, 777, 60, Button::Left, 10, 1, true);
    assert_eq!(notes(&pair.ba), vec![(note::REFUSED, DragReason::TooMany as u8)]);
    assert_eq!(pair.b.drags.incoming().len(), MAX_DRAGS_PER_PEER);
    // Another computer is not held back by it.
    let c = Side::new(0xC, 100, true);
    let _bc = pair.b.greet(&c);
    pair.b.drags.heard(c.id, 100);
    pair.b.drags.on_start(c.id, 778, 61, Button::Left, 10, 1, true);
    assert_eq!(pair.b.drags.incoming().len(), MAX_DRAGS_PER_PEER + 1);
}

#[test]
fn the_start_leaves_through_the_connection_whose_announcement_is_live_or_not_at_all() {
    let pair = Pair::new(100, 100);
    let drag_id = pair.a.drags.begin(pair.b.id, 5, source(&[("a.txt", 10)])).unwrap();
    let first = pop(&pair.ab).expect("the start was sent by the table itself");
    assert!(matches!(first, Message::FileDragStart { drag_id: id, epoch: 5, total_bytes: 10, file_count: 1, .. } if id == drag_id));
    assert!(pair.ab.lock().unwrap().is_empty(), "the list follows only when asked for");

    // The peer came back and has announced nothing on the new connection (an older version
    // would not): the old route is gone from the table, and nothing is sent on the new one.
    let again = pair.a.greet(&pair.b);
    again.lock().unwrap().clear();
    assert!(matches!(pair.a.drags.begin(pair.b.id, 6, source(&[("a.txt", 10)])), Err(DragReason::Off)));
    assert!(!pair.a.drags.announce(drag_id), "the drag of the old connection ended with it");
    assert!(again.lock().unwrap().is_empty() && pair.ab.lock().unwrap().is_empty());

    // A connection that cannot take the start: no drag is begun.
    let c = Side::new(0xC, 100, true);
    pair.a.drags.greet(c.id, Arc::new(|_| false));
    pair.a.drags.heard(c.id, 100);
    assert!(matches!(pair.a.drags.begin(c.id, 7, source(&[("a.txt", 10)])), Err(DragReason::Link)));
    assert!(!pair.a.drags.any() && pair.a.transfers.snapshot().iter().all(|t| t.state != TransferState::Offered));
}

#[test]
fn a_picture_is_decoded_only_for_a_drag_of_that_peer_that_may_still_send() {
    let decoded = || DECODED.with(|n| n.get());
    let pair = Pair::new(100, 100);
    let c = Side::new(0xC, 100, true);
    let (drag_id, _) = pair.begin(5, &[("a.txt", 10)]);
    pair.to_b();
    let before = decoded();
    // No such drag; a drag of another computer; a computer that announced nothing.
    for _ in 0..3 * MAX_OFFERS_PER_WINDOW {
        pair.b.take(pair.a.id, Message::FileDragPicture { drag_id: drag_id ^ 1, png: png(8, 8) });
    }
    pair.b.take(c.id, Message::FileDragPicture { drag_id, png: png(8, 8) });
    assert_eq!(decoded(), before, "nothing was given to the decoder");
    // And none of that spent what the peer may send: its real picture is taken.
    pair.b.take(pair.a.id, Message::FileDragPicture { drag_id, png: png(8, 8) });
    assert_eq!(decoded(), before + 1);
    assert!(pair.b.drags.incoming()[0].picture.is_some());
    // One picture per drag.
    pair.b.take(pair.a.id, Message::FileDragPicture { drag_id, png: png(9, 9) });
    assert_eq!(decoded(), before + 1);
}

/// Run on Windows; the macOS mark is type-checked only.
#[cfg(windows)]
#[test]
fn a_program_that_already_lies_in_the_folder_unmarked_is_marked_when_a_drag_reuses_it() {
    use seam_clipboard::origin::{origin_mark, ZONE_IDENTIFIER_TEXT};
    let pair = Pair::new(100, 100);
    let files = [("tool.exe", 64u64), ("notes.txt", 5)];
    fs::create_dir_all(&pair.b.dir).unwrap();
    fs::write(pair.b.dir.join("tool.exe"), vec![b't'; 64]).unwrap();
    fs::write(pair.b.dir.join("notes.txt"), vec![b'n'; 5]).unwrap();
    assert_eq!(origin_mark(&pair.b.dir.join("tool.exe")), None);

    let (_, transfer_id) = pair.begin(5, &files);
    pair.to_b();
    let receiver = pair.b.drags.accept(pair.a.id, &header(transfer_id, &files)).unwrap().unwrap();
    stream(receiver, &files).unwrap();
    assert!(pair.b.drags.dropped_here(5));
    soon("the files are moved in", || !pair.b.drags.any());
    // The same bytes were there: no second copy, and the one file carries the mark now.
    let mut names: Vec<String> = fs::read_dir(&pair.b.dir).unwrap().flatten().map(|e| name_of(&e.path())).collect();
    names.sort();
    assert_eq!(names, ["notes.txt", "tool.exe"]);
    assert_eq!(origin_mark(&pair.b.dir.join("tool.exe")).as_deref(), Some(ZONE_IDENTIFIER_TEXT));
    assert_eq!(origin_mark(&pair.b.dir.join("notes.txt")), None);
}

#[test]
fn off_guard_refuses_unsolicited_drag_files_with_or_without_clipboard_sync() {
    for sync in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("tool.exe");
        fs::write(&path, b"original").unwrap();
        let mgr = ClipboardManager::new(
            Uuid::new_v4(), Arc::new(seam_clipboard::MockClipboard::new()),
            Some(tmp.path().to_owned()), sync, 100, broadcast::channel(8).0,
        );
        let handler = DaemonBulkHandler {
            backend: Arc::clone(&mgr.backend),
            state: Arc::clone(&mgr.state),
            transfers: Arc::clone(&mgr.transfers),
            active_inbound_bytes: Arc::clone(&mgr.active_inbound_bytes),
            has_pending_local_offer: Arc::clone(&mgr.has_pending_local_offer),
            history: Arc::clone(&mgr.history),
            write_order: Arc::clone(&mgr.write_order),
        };
        let hdr = header(DRAG_TRANSFER_BIT | 9, &[("tool.exe", 8)]);
        assert!(!mgr.file_drags().is_on());
        assert!(handler.accept_transfer(Uuid::new_v4(), &hdr).is_err(), "sync={sync}");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(seam_clipboard::origin::origin_mark(&path), None);
        #[cfg(windows)]
        assert!(!tmp.path().join("tool.exe:Zone.Identifier").try_exists().unwrap());
    }
}
