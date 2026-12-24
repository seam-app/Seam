//! Dragging files between computers: who may be told about it, the table of drags, and the
//! transfer slot of a drag. See "Dragging files" in ARCHITECTURE.md.
//!
//! This is the half that needs no crossing: nothing here notices a drag or ends one. The
//! crossing calls [`FileDrags::begin`] on the computer that has the files and
//! [`FileDrags::dropped_here`] on the other when the hand lets go.
//!
//! **Apart from the clipboard.** The table has its own lock and is never touched by a copy, a
//! paste or an offer: that is what keeps a running drag alive when a word is copied on either
//! computer, and a paste alive when something is dragged. A bulk transfer belongs to a drag
//! when the top bit of its number is set, and [`FileDrags::accept`] decides about it before
//! any rule of the clipboard is asked.
//!
//! **Threads and the lock.** [`FileDrags::greet`], [`FileDrags::heard`], [`FileDrags::forget`],
//! [`FileDrags::on_start`] and [`FileDrags::dropped_here`] may run on the inject thread. So the
//! table's lock is only ever held for a few map operations and queued sends: checking a list of
//! names, building its fragments, comparing a bulk header with it and decoding a picture all
//! happen outside it, with the state looked at again afterwards. The engine never holds its own
//! `hot` lock while it calls in here. What those five do never touches a disk on the calling
//! thread, with or without a bulk runtime: it goes to a bulk worker or a thread of its own.
//! With dragging off the inject thread takes the lock only when a peer connects, disconnects or
//! announces something; a `FileDragStart` is dropped after one atomic load.
//!
//! **Switched off** (the default) the table is empty and stays empty: nothing is announced,
//! every message of a drag is dropped unread, and each hook in `clipboard.rs` returns after one
//! atomic load or one bit test.

use std::sync::atomic::AtomicUsize;

use seam_clipboard::origin::{is_program_path, mark_received};
use seam_clipboard::{DragBackend, NoDrag};
use seam_proto::{Button, PromisedEntry, MAX_FILE_DRAG_PICTURE_BYTES};

use super::disk_space::{DiskProbe, SystemDisk};
use super::file_offer::valid_tree;
use super::*;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::png as test_picture;

/// Set in the number of every bulk transfer that carries a drag. Copies and pastes count from
/// one and never reach it.
pub const DRAG_TRANSFER_BIT: u64 = 1 << 63;

/// A drag that was not dropped by then is over, on both computers.
pub const DRAG_LIFETIME: Duration = Duration::from_secs(10 * 60);

/// The largest picture of a drag, in pixels. Its size in bytes: `MAX_FILE_DRAG_PICTURE_BYTES`.
pub const MAX_DRAG_PICTURE_SIZE: (u32, u32) = (288, 192);

/// Kept free beyond the size of the files, so that a drag never fills a disk to the last byte.
const DISK_RESERVE_BYTES: u64 = 16 * 1024 * 1024;

const MAX_MANIFEST_PATH_BYTES: usize = 256 * 1024;

/// How many ended drags are remembered per table, so that their numbers are not taken again.
const MAX_TOMBSTONES: usize = 64;
/// How long a drag may stay open after the hand let go without its bytes being under way.
/// The request and the first bytes follow a drop at once; half a minute covers a bulk lane
/// that is reconnecting, and no more than that: a drop must not become a standing permission
/// to fetch the files later.
pub const DROP_START_DEADLINE: Duration = Duration::from_secs(30);
/// Drags between this computer and one peer that the table holds at a time, each way: the one
/// in the hand and a few whose copies still run.
pub const MAX_DRAGS_PER_PEER: usize = 4;

pub fn is_drag_transfer(transfer_id: u64) -> bool {
    transfer_id & DRAG_TRANSFER_BIT != 0
}

/// `kind` of a `FileDragNote`.
pub mod note {
    /// The receiver takes the drag.
    pub const ACCEPTED: u8 = 1;
    /// The receiver does not; `detail` is a [`super::DragReason`].
    pub const REFUSED: u8 = 2;
    /// The receiver asks for the bytes, once.
    pub const SEND: u8 = 3;
    /// The hand let go on the receiver. `detail` 0: on a target; 1: into the fallback folder.
    pub const DROPPED: u8 = 4;
    /// The receiver ended the drag.
    pub const CANCELLED: u8 = 5;
    /// The files are in place.
    pub const DONE: u8 = 6;
    /// The copy failed on the receiver; `detail` is a [`super::DragReason`].
    pub const FAILED: u8 = 7;
    /// The sender took the drag back; `detail` is a [`super::DragReason`].
    pub const WITHDRAWN: u8 = 8;
}

/// Why a drag is refused, failed or withdrawn: `detail` of those notes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DragReason {
    /// Dragging files is off on one of the two computers, or the other is too old to know it.
    Off = 0,
    /// More than the smaller "Max file size" of the two computers.
    Limit = 1,
    TooMany = 2,
    DiskSpace = 3,
    /// The receiving disk cannot hold one of the files (FAT32 and 4 GiB).
    FileSystem = 4,
    Unreadable = 5,
    /// What arrived is not what was announced, or a file changed since it was picked up.
    Changed = 6,
    Link = 7,
}

/// How a computer is told something about a drag. `false`: it could not be queued.
pub type DragSend = Arc<dyn Fn(Message) -> bool + Send + Sync>;

/// The files of a drag on the computer that has them. Paths never leave that computer.
pub struct DragSource {
    specs: Vec<OutboundFileSpec>,
    entries: Vec<PromisedEntry>,
    total_bytes: u64,
    file_count: u32,
}

impl DragSource {
    /// Walk dragged paths as a copy does (symlinks are skipped, names sanitised). Reads the
    /// disk: never on an input thread. `limit_bytes`: see [`FileDrags::limit_bytes_with`].
    pub fn from_paths(paths: &[PathBuf], limit_bytes: u64) -> Result<Self, DragReason> {
        let files = LocalFiles::snapshot(paths, limit_bytes).map_err(|reason| {
            if reason.contains("exceeds max") || reason.contains("size overflow") {
                DragReason::Limit
            } else if reason.contains("file count exceeds") {
                DragReason::TooMany
            } else {
                DragReason::Unreadable
            }
        })?;
        Ok(Self::new(Arc::unwrap_or_clone(files.specs), Arc::unwrap_or_clone(files.entries)))
    }

    /// Ready-made entries: tests and benches with generated bytes.
    pub fn from_specs(specs: Vec<OutboundFileSpec>) -> Self {
        let entries = specs
            .iter()
            .map(|s| PromisedEntry { rel_path: s.rel_path.clone(), is_dir: s.is_dir, size: s.size, modified_ms: 0 })
            .collect();
        Self::new(specs, entries)
    }

    fn new(specs: Vec<OutboundFileSpec>, entries: Vec<PromisedEntry>) -> Self {
        let total_bytes = entries.iter().fold(0u64, |sum, e| sum.saturating_add(e.size));
        let file_count = entries.iter().filter(|e| !e.is_dir).count() as u32;
        Self { specs, entries, total_bytes, file_count }
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn file_count(&self) -> u32 {
        self.file_count
    }
}

/// A drag as the interface will show it. No names: what is listed is in `Snapshot.transfers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DragView {
    pub drag_id: u64,
    pub peer: HostId,
    pub epoch: u64,
    pub total_bytes: u64,
    pub file_count: u32,
    /// The receiver has the whole list and takes the drag.
    pub accepted: bool,
    pub dropped: bool,
    /// Incoming only: the sender's picture, when one came and passed the checks.
    pub picture: Option<Arc<Vec<u8>>>,
}

struct Link {
    send: DragSend,
    /// The limit the peer announced on this connection, in MiB. Zero: nothing, or "off".
    heard: u32,
    /// Whether this computer announced a limit to the peer on this connection.
    told: bool,
    /// The focus epoch of the peer's last start: a grant carries one drag.
    last_start_epoch: u64,
}

#[derive(PartialEq)]
enum OutState {
    Offered,
    Serving,
    Sent,
}

struct Outgoing {
    peer: HostId,
    epoch: u64,
    transfer_id: u64,
    specs: Arc<Vec<OutboundFileSpec>>,
    entries: Arc<Vec<PromisedEntry>>,
    total_bytes: u64,
    file_count: u32,
    state: OutState,
    accepted: bool,
    /// When the receiver said the hand let go there.
    dropped: Option<Instant>,
    /// When the last byte was sent: the receiver's "done" is awaited from then.
    sent: Option<Instant>,
    born: Instant,
    cancel: TransferCancel,
    ui: String,
}

impl Outgoing {
    /// Over by the clock: never dropped in its lifetime, dropped but not asked for in time,
    /// or sent and never confirmed.
    fn stale(&self, now: Instant, lifetime: Duration, drop_deadline: Duration) -> bool {
        let since = |at: Instant| now.saturating_duration_since(at);
        match (self.dropped, &self.state) {
            (None, _) => since(self.born) >= lifetime,
            (Some(at), OutState::Offered) => since(at) >= drop_deadline,
            (Some(_), OutState::Serving) => false,
            // The bytes of a small drag go out before the drop; "done" can only follow it.
            (Some(dropped), OutState::Sent) => self.sent.is_some_and(|at| since(at.max(dropped)) >= lifetime),
        }
    }
}

/// Files that arrived whole and wait in their staging folder for the drop.
struct Staged {
    dir: PathBuf,
    top_level_order: Vec<String>,
    paths: Vec<PathBuf>,
    is_dir: Vec<bool>,
    sizes: Vec<u64>,
    hashes: Vec<[u8; 32]>,
}

struct Accepted {
    transfer_id: u64,
    entries: Vec<PromisedEntry>,
    paths: Vec<PathBuf>,
    ui: String,
}

enum InState {
    /// Announced with the grant; the list of names is still on its way.
    Started,
    /// The list is in and fits. The bytes are asked for at the drop.
    Listed,
    /// The bytes are asked for: the one bulk transfer of this drag may come.
    Requested,
    Receiving(TransferCancel),
    Staged(Staged),
    /// Being moved into the folder: past the point where a cancel could still stop it.
    Committing,
}

struct Incoming {
    from: HostId,
    epoch: u64,
    total_bytes: u64,
    file_count: u32,
    state: InState,
    accepted: Option<Arc<Accepted>>,
    /// When the hand let go here.
    dropped: Option<Instant>,
    born: Instant,
    picture: Option<Arc<Vec<u8>>>,
}

impl Incoming {
    /// Over by the clock: never dropped in its lifetime, or dropped while its bytes are still
    /// not under way.
    fn stale(&self, now: Instant, lifetime: Duration, drop_deadline: Duration) -> bool {
        let since = |at: Instant| now.saturating_duration_since(at);
        match self.dropped {
            None => since(self.born) >= lifetime,
            Some(at) => {
                matches!(self.state, InState::Started | InState::Listed | InState::Requested) && since(at) >= drop_deadline
            }
        }
    }
}

/// The list of names of a drag while its fragments arrive, or whole and waiting for its start.
struct Manifest {
    drag_id: u64,
    transfer_id: u64,
    entries: Vec<PromisedEntry>,
    path_bytes: usize,
    complete: bool,
}

struct Inner {
    on: bool,
    limit_mb: u32,
    links: HashMap<HostId, Link>,
    outgoing: HashMap<u64, Outgoing>,
    incoming: HashMap<u64, Incoming>,
    manifests: HashMap<HostId, Manifest>,
    rate: HashMap<HostId, VecDeque<Instant>>,
    gone: VecDeque<(HostId, u64)>,
    bulk: Option<Arc<BulkNode>>,
    disk: Arc<dyn DiskProbe>,
    backend: Arc<dyn DragBackend>,
    lifetime: Duration,
    drop_deadline: Duration,
    /// Staging folders of drags that ended, removed once the lock is released.
    trash: Vec<PathBuf>,
}

impl Inner {
    /// What this computer announces: its limit in MiB while dragging is on, otherwise zero.
    fn said(&self) -> u32 {
        if self.on {
            self.limit_mb
        } else {
            0
        }
    }

    fn knows(&self, peer: HostId) -> bool {
        self.said() > 0 && self.links.get(&peer).is_some_and(|l| l.heard > 0)
    }

    /// The one way a `FileDrag*` message leaves this computer: only while dragging is on
    /// here and the peer's announcement of this connection is live.
    fn send(&self, peer: HostId, message: Message) -> bool {
        self.knows(peer) && self.links.get(&peer).is_some_and(|l| (l.send)(message))
    }

    fn note(&self, peer: HostId, drag_id: u64, kind: u8, detail: u8) -> bool {
        self.send(peer, Message::FileDragNote { drag_id, kind, detail })
    }

    /// The smaller limit of the two computers, in bytes.
    fn limit_bytes(&self, peer: HostId) -> u64 {
        let heard = self.links.get(&peer).map_or(0, |l| l.heard);
        u64::from(self.said().min(heard)) * 1024 * 1024
    }

    /// Starts, lists and pictures of one peer share the limit of its clipboard offers.
    fn allow(&mut self, peer: HostId) -> bool {
        let now = Instant::now();
        let history = self.rate.entry(peer).or_default();
        while history.front().is_some_and(|&t| now.saturating_duration_since(t) >= OFFER_RATE_WINDOW) {
            history.pop_front();
        }
        if history.len() >= MAX_OFFERS_PER_WINDOW {
            return false;
        }
        history.push_back(now);
        true
    }

    fn bury(&mut self, peer: HostId, drag_id: u64) {
        if self.gone.len() == MAX_TOMBSTONES {
            self.gone.pop_front();
        }
        self.gone.push_back((peer, drag_id));
    }

    fn buried(&self, peer: HostId, drag_id: u64) -> bool {
        self.gone.contains(&(peer, drag_id))
    }

    fn runtime(&self) -> Option<tokio::runtime::Handle> {
        self.bulk.as_ref().map(|b| b.runtime_handle().clone())
    }
}

/// See the module text.
pub struct FileDrags {
    downloads_dir: PathBuf,
    transfers: Arc<TransferTracker>,
    /// Drags in the table. Zero is the whole answer of the hooks while dragging is off.
    live: AtomicUsize,
    on: AtomicBool,
    /// Bytes of drags being received: their own budget, apart from pastes.
    inbound_bytes: Arc<AtomicU64>,
    inner: Mutex<Inner>,
    #[cfg(test)]
    heard_log: Mutex<Vec<String>>,
}

fn random_id() -> u64 {
    loop {
        let id = Uuid::new_v4().as_u128() as u64 & !DRAG_TRANSFER_BIT;
        if id != 0 {
            return id;
        }
    }
}

/// Run disk work away from the caller: on a bulk worker when there is a runtime, otherwise
/// here if the caller allows it, otherwise on a thread of its own.
fn off_thread(runtime: Option<tokio::runtime::Handle>, here: bool, work: impl FnOnce() + Send + 'static) {
    match runtime {
        Some(rt) => drop(rt.spawn_blocking(work)),
        None if here => work(),
        None => drop(std::thread::Builder::new().name("seam-file-drag".into()).spawn(work)),
    }
}

/// What the transfer list shows for a drag: the one thing dragged, or how many.
fn summary_name(entries: &[PromisedEntry]) -> String {
    let mut roots = entries.iter().filter(|e| !e.rel_path.contains('/'));
    match (roots.next(), roots.next()) {
        (Some(only), None) => sanitize_name(&only.rel_path, MAX_SUMMARY_NAME_LEN, "Dragged file"),
        _ => format!("{} dragged items", entries.iter().filter(|e| !e.rel_path.contains('/')).count()),
    }
}

/// Width and height from the header of a PNG, without decoding anything.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" || &png[12..16] != b"IHDR" {
        return None;
    }
    let be = |at: usize| u32::from_be_bytes([png[at], png[at + 1], png[at + 2], png[at + 3]]);
    Some((be(16), be(20)))
}

/// Whether `png` may be the picture of a drag: small in bytes, small in pixels by its header,
/// and only then decoded as a check.
pub fn valid_picture(png: &[u8]) -> bool {
    picture_fits(png) && picture_decodes(png)
}

/// The part of [`valid_picture`] that decodes nothing: bytes, and the size in the header.
fn picture_fits(png: &[u8]) -> bool {
    png.len() <= MAX_FILE_DRAG_PICTURE_BYTES
        && png_size(png).is_some_and(|(w, h)| {
            w > 0 && h > 0 && w <= MAX_DRAG_PICTURE_SIZE.0 && h <= MAX_DRAG_PICTURE_SIZE.1
        })
}

fn picture_decodes(png: &[u8]) -> bool {
    #[cfg(test)]
    tests::DECODED.with(|n| n.set(n.get() + 1));
    validate_png_bytes(png).is_ok_and(|size| size.0 <= MAX_DRAG_PICTURE_SIZE.0 && size.1 <= MAX_DRAG_PICTURE_SIZE.1)
}

impl FileDrags {
    pub(super) fn new(downloads_dir: PathBuf, transfers: Arc<TransferTracker>, limit_mb: u32) -> Arc<Self> {
        Arc::new(Self {
            downloads_dir,
            transfers,
            live: AtomicUsize::new(0),
            on: AtomicBool::new(false),
            inbound_bytes: Arc::default(),
            #[cfg(test)]
            heard_log: Mutex::default(),
            inner: Mutex::new(Inner {
                on: false,
                limit_mb,
                links: HashMap::new(),
                outgoing: HashMap::new(),
                incoming: HashMap::new(),
                manifests: HashMap::new(),
                rate: HashMap::new(),
                gone: VecDeque::new(),
                bulk: None,
                disk: Arc::new(SystemDisk),
                backend: Arc::new(NoDrag),
                lifetime: DRAG_LIFETIME,
                drop_deadline: DROP_START_DEADLINE,
                trash: Vec::new(),
            }),
        })
    }

    /// Run `f` under the table's lock. **`f` must be short**: a few map operations and queued
    /// sends, never work that grows with the number of files of a drag, and never a disk. The
    /// inject thread waits for this lock. Staging folders of drags that `f` ended are removed
    /// after the lock is released, on a bulk worker when there is one.
    fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        self.locked(true, f)
    }

    /// [`Self::with`] for the inject thread: no disk is touched on the calling thread, with or
    /// without a bulk runtime.
    fn with_on_input<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        self.locked(false, f)
    }

    fn locked<R>(&self, disk_here: bool, f: impl FnOnce(&mut Inner) -> R) -> R {
        let (result, trash, runtime) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let result = f(&mut inner);
            self.live.store(inner.outgoing.len() + inner.incoming.len(), Ordering::Release);
            (result, std::mem::take(&mut inner.trash), inner.runtime())
        };
        if !trash.is_empty() {
            let remove = move || {
                for dir in trash {
                    let _ = fs::remove_dir_all(dir);
                }
            };
            off_thread(runtime, disk_here, remove);
        }
        result
    }

    /// Whether dragging files is on here. One atomic load.
    #[inline]
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    /// Whether any drag is in the table. One atomic load.
    #[inline]
    pub fn any(&self) -> bool {
        self.live.load(Ordering::Acquire) != 0
    }

    // --- The announcement -------------------------------------------------------------------

    /// A peer connected. `send` reaches it over the control stream. Announces this computer's
    /// limit when dragging is on, and nothing at all when it is off. What the peer said on an
    /// earlier connection no longer counts.
    pub fn greet(&self, peer: HostId, send: DragSend) {
        self.with_on_input(|inner| {
            self.end_all_with(inner, peer);
            let said = inner.said();
            if said > 0 {
                send(Message::Motion(seam_core::file_drag::beacon(said)));
            }
            inner.links.insert(peer, Link { send, heard: 0, told: said > 0, last_start_epoch: 0 });
        });
    }

    /// The peer announced its limit, in MiB. Zero takes an earlier announcement back.
    pub fn heard(&self, peer: HostId, limit_mb: u32) {
        self.with_on_input(|inner| {
            let Some(link) = inner.links.get_mut(&peer) else {
                return;
            };
            link.heard = limit_mb;
            if limit_mb == 0 {
                self.end_all_with(inner, peer);
            }
        });
    }

    /// The connection to `peer` ended: everything it said is forgotten, and its drags end.
    pub fn forget(&self, peer: HostId) {
        self.with_on_input(|inner| {
            inner.links.remove(&peer);
            inner.manifests.remove(&peer);
            inner.rate.remove(&peer);
            self.end_all_with(inner, peer);
        });
    }

    /// The control thread heard that `peer` is gone: its drags end. What it announced is
    /// forgotten by [`Self::forget`], in the queue the announcement came through, so that a
    /// late notice cannot wipe what a new connection has said.
    pub(super) fn peer_gone(&self, peer: HostId) {
        if self.any() {
            self.with(|inner| self.end_all_with(inner, peer));
        }
    }

    /// Switch dragging on or off, or change the limit. Every connected peer is told a new
    /// limit; "off" is told only to the peers that were told a limit on this connection.
    pub fn configure(&self, on: Option<bool>, limit_mb: u32) {
        self.with(|inner| {
            let before = inner.said();
            if let Some(on) = on {
                inner.on = on;
            }
            inner.limit_mb = limit_mb;
            let said = inner.said();
            self.on.store(said > 0, Ordering::Release);
            if said == before {
                return;
            }
            if said == 0 {
                // The drags end while their notes may still be sent, then the word "off".
                let (out, inc): (Vec<u64>, Vec<u64>) =
                    (inner.outgoing.keys().copied().collect(), inner.incoming.keys().copied().collect());
                inner.on = true;
                inner.limit_mb = before;
                for id in out {
                    self.withdraw_locked(inner, id, DragReason::Off, TransferState::Cancelled);
                }
                for id in inc {
                    self.cancel_incoming_locked(inner, id, DragReason::Off);
                }
                inner.on = false;
                inner.limit_mb = limit_mb;
                inner.manifests.clear();
            }
            for link in inner.links.values_mut() {
                if said > 0 || link.told {
                    (link.send)(Message::Motion(seam_core::file_drag::beacon(said)));
                    link.told = said > 0;
                }
            }
        });
    }

    /// The largest drag that may go between this computer and `peer`, in bytes, and whether
    /// the peer's limit is the smaller one. `None`: dragging to that computer is not possible
    /// (off here, off there, or it has not announced anything).
    pub fn limit_bytes_with(&self, peer: HostId) -> Option<(u64, bool)> {
        if !self.is_on() {
            return None;
        }
        self.with(|inner| {
            let heard = inner.links.get(&peer).map_or(0, |l| l.heard);
            inner.knows(peer).then(|| (inner.limit_bytes(peer), heard < inner.said()))
        })
    }

    pub(super) fn set_bulk(&self, bulk: Option<Arc<BulkNode>>) {
        self.with(|inner| {
            if bulk.is_none() {
                // The Space is left: every link is gone with it.
                let peers: Vec<HostId> = inner.links.keys().copied().collect();
                for peer in peers {
                    self.end_all_with(inner, peer);
                }
                inner.links.clear();
                inner.manifests.clear();
                inner.rate.clear();
            }
            inner.bulk = bulk;
        });
    }

    /// The system's drag on this computer. No real one exists yet: see `seam_clipboard::drag`.
    pub fn set_backend(&self, backend: Arc<dyn DragBackend>) {
        self.with(|inner| inner.backend = backend);
    }

    pub fn backend(&self) -> Arc<dyn DragBackend> {
        self.with(|inner| Arc::clone(&inner.backend))
    }

    /// Tests give the disk any size and file system.
    pub fn set_disk_probe(&self, disk: Arc<dyn DiskProbe>) {
        self.with(|inner| inner.disk = disk);
    }

    #[cfg(test)]
    pub(crate) fn set_lifetime(&self, lifetime: Duration) {
        self.with(|inner| inner.lifetime = lifetime);
    }

    #[cfg(test)]
    pub(crate) fn set_drop_deadline(&self, deadline: Duration) {
        self.with(|inner| inner.drop_deadline = deadline);
    }

    /// Test only: note what arrived from the network on this computer.
    #[cfg(test)]
    pub(crate) fn record(&self, message: &Message) {
        self.heard_log.lock().unwrap().push(tests::kind_of(message));
    }

    #[cfg(test)]
    pub(crate) fn recorded(&self) -> Vec<String> {
        self.heard_log.lock().unwrap().clone()
    }

    // --- Ending -----------------------------------------------------------------------------

    fn finish_ui(&self, inner: &Inner, ui: &str, state: TransferState) {
        self.transfers.finish_with_state(ui, state);
        if let Some(rt) = inner.runtime() {
            schedule_transfer_expiry(Arc::clone(&self.transfers), rt);
        }
    }

    fn end_out(&self, inner: &mut Inner, id: u64, state: TransferState) -> bool {
        let Some(out) = inner.outgoing.remove(&id) else {
            return false;
        };
        out.cancel.stop();
        self.finish_ui(inner, &out.ui, state);
        inner.bury(out.peer, id);
        true
    }

    /// End an incoming drag. One that is being moved into the folder is past stopping.
    fn end_in(&self, inner: &mut Inner, id: u64, state: TransferState) -> bool {
        if inner.incoming.get(&id).is_none_or(|d| matches!(d.state, InState::Committing)) {
            return false;
        }
        self.remove_in(inner, id, state)
    }

    fn remove_in(&self, inner: &mut Inner, id: u64, state: TransferState) -> bool {
        let Some(drag) = inner.incoming.remove(&id) else {
            return false;
        };
        match drag.state {
            InState::Receiving(cancel) => cancel.stop(),
            InState::Staged(staged) => inner.trash.push(staged.dir),
            _ => {}
        }
        if let Some(accepted) = &drag.accepted {
            self.finish_ui(inner, &accepted.ui, state);
        }
        if inner.manifests.get(&drag.from).is_some_and(|m| m.drag_id == id) {
            inner.manifests.remove(&drag.from);
        }
        inner.bury(drag.from, id);
        true
    }

    fn end_all_with(&self, inner: &mut Inner, peer: HostId) {
        let out: Vec<u64> = inner.outgoing.iter().filter(|(_, d)| d.peer == peer).map(|(id, _)| *id).collect();
        let inc: Vec<u64> = inner.incoming.iter().filter(|(_, d)| d.from == peer).map(|(id, _)| *id).collect();
        for id in out {
            self.end_out(inner, id, TransferState::Cancelled);
        }
        for id in inc {
            self.end_in(inner, id, TransferState::Cancelled);
        }
    }

    fn withdraw_locked(&self, inner: &mut Inner, id: u64, reason: DragReason, state: TransferState) -> bool {
        let Some(peer) = inner.outgoing.get(&id).map(|d| d.peer) else {
            return false;
        };
        inner.note(peer, id, note::WITHDRAWN, reason as u8);
        self.end_out(inner, id, state)
    }

    fn cancel_incoming_locked(&self, inner: &mut Inner, id: u64, reason: DragReason) -> bool {
        let Some(from) = inner.incoming.get(&id).map(|d| d.from) else {
            return false;
        };
        if !self.end_in(inner, id, TransferState::Cancelled) {
            return false;
        }
        inner.note(from, id, note::CANCELLED, reason as u8);
        true
    }

    /// Drags that were never dropped die after [`DRAG_LIFETIME`], with no message: the other
    /// computer runs the same clock.
    fn prune(&self, inner: &mut Inner) {
        let now = Instant::now();
        let (lifetime, deadline) = (inner.lifetime, inner.drop_deadline);
        let out: Vec<(u64, bool)> = inner
            .outgoing
            .iter()
            .filter(|(_, d)| d.stale(now, lifetime, deadline))
            .map(|(id, d)| (*id, d.dropped.is_some()))
            .collect();
        let inc: Vec<(u64, bool)> = inner
            .incoming
            .iter()
            .filter(|(_, d)| d.stale(now, lifetime, deadline))
            .map(|(id, d)| (*id, d.dropped.is_some()))
            .collect();
        for (id, dropped) in out {
            if dropped {
                // After a drop the two clocks no longer run together: say it.
                self.withdraw_locked(inner, id, DragReason::Link, TransferState::Failed);
            } else {
                self.end_out(inner, id, TransferState::Cancelled);
            }
        }
        for (id, dropped) in inc {
            if dropped {
                if let Some(from) = inner.incoming.get(&id).map(|d| d.from) {
                    if self.end_in(inner, id, TransferState::Failed) {
                        inner.note(from, id, note::FAILED, DragReason::Link as u8);
                    }
                }
            } else {
                self.end_in(inner, id, TransferState::Cancelled);
            }
        }
    }

    /// Look again when the youngest drag is due to die, so that staged files do not wait for
    /// the next message to be removed.
    fn arm_expiry(self: &Arc<Self>, inner: &Inner, after: Duration) {
        if let Some(rt) = inner.runtime() {
            let drags = Arc::clone(self);
            rt.spawn(async move {
                tokio::time::sleep(after + Duration::from_millis(50)).await;
                drags.with(|inner| drags.prune(inner));
            });
        }
    }

    /// The cursor is on `new_focus_host` now. A drag lives for one grant: one that was not
    /// dropped ends when the cursor leaves the computer it was dragged to. No message: the
    /// other computer sees the same change of focus.
    pub fn focus_moved(&self, local: HostId, new_focus_host: HostId) {
        if !self.any() {
            return;
        }
        self.with(|inner| {
            let out: Vec<u64> = inner
                .outgoing
                .iter()
                .filter(|(_, d)| d.dropped.is_none() && d.peer != new_focus_host)
                .map(|(id, _)| *id)
                .collect();
            for id in out {
                self.end_out(inner, id, TransferState::Cancelled);
            }
            if new_focus_host != local {
                let inc: Vec<u64> =
                    inner.incoming.iter().filter(|(_, d)| d.dropped.is_none()).map(|(id, _)| *id).collect();
                for id in inc {
                    self.end_in(inner, id, TransferState::Cancelled);
                }
            }
        });
    }

    /// The user cancelled a transfer in the list (`None`: all of them).
    pub(super) fn cancel_ui(&self, ui: Option<&str>) {
        if !self.any() {
            return;
        }
        self.with(|inner| {
            let out: Vec<u64> = inner
                .outgoing
                .iter()
                .filter(|(_, d)| ui.is_none_or(|ui| ui == d.ui))
                .map(|(id, _)| *id)
                .collect();
            let inc: Vec<u64> = inner
                .incoming
                .iter()
                .filter(|(_, d)| ui.is_none_or(|ui| d.accepted.as_ref().is_some_and(|a| a.ui == ui)))
                .map(|(id, _)| *id)
                .collect();
            for id in out {
                self.withdraw_locked(inner, id, DragReason::Off, TransferState::Cancelled);
            }
            for id in inc {
                self.cancel_incoming_locked(inner, id, DragReason::Off);
            }
        });
    }

    // --- The computer that has the files ----------------------------------------------------

    /// A file drag crosses to `peer` with the grant of `epoch`: the `FileDragStart` goes out
    /// here, through the connection whose announcement is live, right behind that grant.
    /// Returns the drag's number; then call [`Self::announce`]. An earlier drag that was never
    /// dropped is over.
    pub fn begin(self: &Arc<Self>, peer: HostId, epoch: u64, source: DragSource) -> Result<u64, DragReason> {
        // Everything that grows with the number of files happens before the lock.
        let name = summary_name(&source.entries);
        let too_many = source.entries.len() > MAX_BULK_FILES_PER_TRANSFER;
        let (total_bytes, file_count) = (source.total_bytes, source.file_count);
        let (specs, entries) = (Arc::new(source.specs), Arc::new(source.entries));
        self.with(|inner| {
            self.prune(inner);
            if !inner.knows(peer) {
                return Err(DragReason::Off);
            }
            if file_count == 0 {
                return Err(DragReason::Unreadable);
            }
            if too_many {
                return Err(DragReason::TooMany);
            }
            if total_bytes > inner.limit_bytes(peer) {
                return Err(DragReason::Limit);
            }
            let stale: Vec<u64> = inner.outgoing.iter().filter(|(_, d)| d.dropped.is_none()).map(|(id, _)| *id).collect();
            for id in stale {
                self.withdraw_locked(inner, id, DragReason::Off, TransferState::Cancelled);
            }
            // Copies of earlier drags that still run to that computer.
            if inner.outgoing.values().filter(|d| d.peer == peer).count() >= MAX_DRAGS_PER_PEER {
                return Err(DragReason::TooMany);
            }
            let drag_id = loop {
                let id = random_id();
                if !inner.outgoing.contains_key(&id) && !inner.incoming.contains_key(&id) {
                    break id;
                }
            };
            let transfer_id = DRAG_TRANSFER_BIT | random_id();
            // The same check and the same connection as every other message of a drag: a peer
            // that came back as an older version in the meantime gets nothing.
            let start = Message::FileDragStart { drag_id, epoch, button: Button::Left, total_bytes, file_count };
            if !inner.send(peer, start) {
                return Err(DragReason::Link);
            }
            let ui = outbound_ui(peer, transfer_id);
            self.transfers.insert(ui.clone(), name, total_bytes, peer, TransferDirection::Out, TransferState::Offered);
            inner.outgoing.insert(
                drag_id,
                Outgoing {
                    peer,
                    epoch,
                    transfer_id,
                    specs,
                    entries,
                    total_bytes,
                    file_count,
                    state: OutState::Offered,
                    accepted: false,
                    dropped: None,
                    sent: None,
                    born: Instant::now(),
                    cancel: TransferCancel::default(),
                    ui,
                },
            );
            self.arm_expiry(inner, inner.lifetime);
            Ok(drag_id)
        })
    }

    /// Send the list of names of a drag begun here, in fragments that fit a control frame. The
    /// fragments are built outside the lock; each is sent under it, checked like every message.
    pub fn announce(&self, drag_id: u64) -> bool {
        let Some((peer, transfer_id, entries)) = self
            .with(|inner| inner.outgoing.get(&drag_id).map(|d| (d.peer, d.transfer_id, Arc::clone(&d.entries))))
        else {
            return false;
        };
        let mut fragments = Vec::new();
        let mut start = 0;
        while start < entries.len() {
            let mut bytes = 0;
            let count = entries[start..]
                .iter()
                .take_while(|entry| {
                    bytes += entry.rel_path.len() + 32;
                    bytes < seam_proto::MAX_FRAME_SIZE - 1024
                })
                .count();
            if count == 0 {
                break;
            }
            let end = start + count;
            fragments.push(Message::FileDragOffer {
                drag_id,
                transfer_id,
                offset: start as u32,
                last: end == entries.len(),
                entries: entries[start..end].to_vec(),
            });
            start = end;
        }
        let whole = start == entries.len();
        for fragment in fragments.into_iter().take_while(|_| whole) {
            let sent = self
                .with(|inner| inner.outgoing.get(&drag_id).is_some_and(|d| d.peer == peer) && inner.send(peer, fragment));
            if !sent {
                self.with(|inner| self.withdraw_locked(inner, drag_id, DragReason::Link, TransferState::Failed));
                return false;
            }
        }
        if !whole {
            self.with(|inner| self.withdraw_locked(inner, drag_id, DragReason::Unreadable, TransferState::Failed));
        }
        whole
    }

    /// Send the picture of a drag begun here. One that is too large is not sent.
    pub fn set_picture(&self, drag_id: u64, png: Vec<u8>) -> bool {
        if !valid_picture(&png) {
            return false;
        }
        self.with(|inner| {
            let Some(peer) = inner.outgoing.get(&drag_id).map(|d| d.peer) else {
                return false;
            };
            inner.send(peer, Message::FileDragPicture { drag_id, png })
        })
    }

    /// Take back a drag begun here.
    pub fn withdraw(&self, drag_id: u64, reason: DragReason) -> bool {
        self.with(|inner| self.withdraw_locked(inner, drag_id, reason, TransferState::Cancelled))
    }

    fn serve(self: &Arc<Self>, inner: &mut Inner, id: u64) {
        // Only for a drag the receiver took: it asks after it has accepted.
        let Some(drag) = inner.outgoing.get_mut(&id).filter(|d| d.accepted && d.state == OutState::Offered) else {
            return;
        };
        let Some(bulk) = inner.bulk.clone() else {
            self.withdraw_locked(inner, id, DragReason::Link, TransferState::Failed);
            return;
        };
        // Served once: a second request finds the drag in another state.
        drag.state = OutState::Serving;
        let (peer, transfer_id, specs, ui, cancel) =
            (drag.peer, drag.transfer_id, Arc::clone(&drag.specs), drag.ui.clone(), drag.cancel.clone());
        let (drags, transfers) = (Arc::clone(self), Arc::clone(&self.transfers));
        bulk.runtime_handle().clone().spawn(async move {
            transfers.mark_active(&ui);
            let progress: seam_net::bulk::OutboundProgressFn = Box::new(move |bytes, total| {
                transfers.update_progress(&ui, bytes, total);
            });
            let sent = cancel
                .run(bulk.send_files(
                    peer,
                    transfer_id,
                    1,
                    "Dragged files".to_string(),
                    Arc::unwrap_or_clone(specs),
                    Some(progress),
                ))
                .await;
            drags.with(|inner| match sent {
                // Stopped by whoever ended the drag.
                None => {}
                Some(Ok(())) => {
                    if let Some(drag) = inner.outgoing.get_mut(&id) {
                        drag.state = OutState::Sent;
                        drag.sent = Some(Instant::now());
                        drags.arm_expiry(inner, inner.lifetime);
                    }
                }
                Some(Err(err)) => {
                    let reason = match &err {
                        seam_net::NetError::Io(_) => DragReason::Unreadable,
                        seam_net::NetError::PeerRejected(why) if why.contains("changed") => DragReason::Changed,
                        _ => DragReason::Link,
                    };
                    tracing::debug!(%peer, drag_id = id, ?reason, "file drag was not sent");
                    drags.withdraw_locked(inner, id, reason, TransferState::Failed);
                }
            });
        });
    }

    // --- The computer the files are dragged to ----------------------------------------------

    /// A `FileDragStart` arrived. `granted`: `from` sent the grant of the focus this computer
    /// holds, lately, and `epoch` is that focus. Anything else is forged, replayed or late and
    /// gets no answer. Runs on the inject thread.
    #[allow(clippy::too_many_arguments)]
    pub fn on_start(
        self: &Arc<Self>,
        from: HostId,
        drag_id: u64,
        epoch: u64,
        button: Button,
        total_bytes: u64,
        file_count: u32,
        granted: bool,
    ) {
        if !self.is_on() {
            return;
        }
        let settle = self.with_on_input(|inner| {
            if !inner.knows(from) {
                return None;
            }
            self.prune(inner);
            if !granted || button != Button::Left || drag_id == 0 || !inner.allow(from) {
                tracing::debug!(%from, drag_id, granted, "ignoring a file drag start");
                return None;
            }
            let link = inner.links.get_mut(&from)?;
            // One drag per grant, and never a number that was used before.
            if epoch <= link.last_start_epoch {
                return None;
            }
            if inner.incoming.contains_key(&drag_id) || inner.outgoing.contains_key(&drag_id) || inner.buried(from, drag_id) {
                return None;
            }
            inner.links.get_mut(&from)?.last_start_epoch = epoch;
            // A new grant: what this peer dragged before and never dropped is over.
            let stale: Vec<u64> =
                inner.incoming.iter().filter(|(_, d)| d.from == from && d.dropped.is_none()).map(|(id, _)| *id).collect();
            for id in stale {
                self.end_in(inner, id, TransferState::Cancelled);
            }
            // `TooMany` also says "too many drags from you are still being copied here".
            let crowded = inner.incoming.values().filter(|d| d.from == from).count() >= MAX_DRAGS_PER_PEER;
            let refusal = if crowded || file_count == 0 || file_count as usize > MAX_BULK_FILES_PER_TRANSFER {
                Some(DragReason::TooMany)
            } else if total_bytes > inner.limit_bytes(from) {
                Some(DragReason::Limit)
            } else {
                None
            };
            if let Some(reason) = refusal {
                inner.note(from, drag_id, note::REFUSED, reason as u8);
                inner.bury(from, drag_id);
                return None;
            }
            inner.incoming.insert(
                drag_id,
                Incoming {
                    from,
                    epoch,
                    total_bytes,
                    file_count,
                    state: InState::Started,
                    accepted: None,
                    dropped: None,
                    born: Instant::now(),
                    picture: None,
                },
            );
            self.arm_expiry(inner, inner.lifetime);
            // The list can be here already: it travels on another path.
            let waiting = inner.manifests.get(&from).is_some_and(|m| m.drag_id == drag_id && m.complete);
            waiting.then(|| inner.runtime())
        });
        // The list is checked and the disk is asked away from the inject thread, always.
        if let Some(runtime) = settle {
            let drags = Arc::clone(self);
            off_thread(runtime, false, move || drags.settle(drag_id));
        }
    }

    /// `FileDragOffer`, `FileDragPicture` and `FileDragNote` from `from`. Control thread.
    pub fn on_message(self: &Arc<Self>, from: HostId, message: Message) {
        if !self.is_on() {
            return;
        }
        match message {
            Message::FileDragOffer { drag_id, transfer_id, offset, last, entries } => {
                self.on_offer(from, drag_id, transfer_id, offset, last, entries);
            }
            Message::FileDragPicture { drag_id, png } => {
                // In this order: the size in bytes and the size in its header (no decoding), then
                // whether this peer has such a drag here and may still send, and only then the
                // decoder, outside the lock.
                if !picture_fits(&png) {
                    return;
                }
                let wanted = self.with(|inner| {
                    inner.knows(from)
                        && inner.incoming.get(&drag_id).is_some_and(|d| d.from == from && d.picture.is_none())
                        && inner.allow(from)
                });
                if !wanted || !picture_decodes(&png) {
                    return;
                }
                self.with(|inner| {
                    if let Some(drag) = inner.incoming.get_mut(&drag_id).filter(|d| d.from == from) {
                        drag.picture = Some(Arc::new(png));
                    }
                });
            }
            Message::FileDragNote { drag_id, kind, detail } => self.on_note(from, drag_id, kind, detail),
            _ => {}
        }
    }

    fn on_offer(
        self: &Arc<Self>,
        from: HostId,
        drag_id: u64,
        transfer_id: u64,
        offset: u32,
        last: bool,
        entries: Vec<PromisedEntry>,
    ) {
        // One fragment fits a control frame, so what is done with it under the lock is bounded.
        let path_bytes: usize = entries.iter().map(|e| e.rel_path.len()).sum();
        let ready = self.with(|inner| {
            if !inner.knows(from) {
                return false;
            }
            self.prune(inner);
            if drag_id == 0 || !is_drag_transfer(transfer_id) || entries.is_empty() || inner.buried(from, drag_id) {
                return false;
            }
            if offset == 0 {
                if !inner.allow(from) {
                    tracing::warn!(%from, "rate-limiting file drag lists from peer");
                    return false;
                }
                inner.manifests.insert(
                    from,
                    Manifest { drag_id, transfer_id, entries: Vec::new(), path_bytes: 0, complete: false },
                );
            }
            let Some(part) = inner.manifests.get_mut(&from) else {
                return false;
            };
            part.path_bytes += path_bytes;
            if part.complete
                || part.drag_id != drag_id
                || part.transfer_id != transfer_id
                || offset as usize != part.entries.len()
                || part.entries.len() + entries.len() > MAX_BULK_FILES_PER_TRANSFER
                || part.path_bytes > MAX_MANIFEST_PATH_BYTES
            {
                let broken = part.drag_id;
                inner.manifests.remove(&from);
                // The drag this list belonged to cannot be completed any more.
                if inner.incoming.get(&broken).is_some_and(|d| d.from == from && matches!(d.state, InState::Started)) {
                    inner.note(from, broken, note::REFUSED, DragReason::Changed as u8);
                    self.end_in(inner, broken, TransferState::Failed);
                }
                return false;
            }
            part.entries.extend(entries);
            if !last {
                return false;
            }
            part.complete = true;
            inner.incoming.get(&drag_id).is_some_and(|d| d.from == from)
        });
        if ready {
            self.settle(drag_id);
        }
    }

    /// The start and the whole list of a drag are here: take it or refuse it. Asks the disk,
    /// so never on an input thread.
    fn settle(&self, drag_id: u64) {
        // Under the lock only the list is taken out of the table. A second call for the same
        // drag finds no list and returns.
        let taken = self.with(|inner| {
            let drag = inner.incoming.get(&drag_id).filter(|d| matches!(d.state, InState::Started))?;
            let (from, total_bytes, file_count) = (drag.from, drag.total_bytes, drag.file_count);
            if !inner.manifests.get(&from).is_some_and(|m| m.drag_id == drag_id && m.complete) {
                return None;
            }
            let list = inner.manifests.remove(&from)?;
            Some((from, total_bytes, file_count, list, Arc::clone(&inner.disk)))
        });
        let Some((from, total_bytes, file_count, list, disk)) = taken else {
            return;
        };

        // Outside it: the disk, and everything that grows with the number of files.
        let (free, largest) = (disk.free_bytes(&self.downloads_dir), disk.max_file_bytes(&self.downloads_dir));
        let meta = ClipboardMeta {
            seq: 1,
            origin: from,
            kind: ClipboardKind::Files,
            summary_name: String::new(),
            total_bytes,
            file_count,
        };
        let paths: Option<Vec<PathBuf>> =
            list.entries.iter().map(|e| validate_and_sanitize_rel_path(&e.rel_path).ok()).collect();
        // Not the tree that was announced: other sizes, another count, unsafe names.
        let verdict = match paths {
            Some(paths) if valid_tree(&list.entries, &meta) => {
                if largest.is_some_and(|max| list.entries.iter().any(|e| e.size > max)) {
                    Err(DragReason::FileSystem)
                } else if free.is_some_and(|free| total_bytes.saturating_add(DISK_RESERVE_BYTES) > free) {
                    Err(DragReason::DiskSpace)
                } else {
                    Ok(paths)
                }
            }
            _ => Err(DragReason::Changed),
        };
        let name = summary_name(&list.entries);
        let transfer_id = list.transfer_id;
        let ui = DaemonBulkHandler::inbound_ui_id(from, transfer_id);
        let accepted = verdict.map(|paths| Arc::new(Accepted { transfer_id, entries: list.entries, paths, ui: ui.clone() }));

        // Under it again: the drag may have ended or changed meanwhile.
        self.with(|inner| {
            let Some(drag) = inner.incoming.get(&drag_id).filter(|d| d.from == from && matches!(d.state, InState::Started))
            else {
                return;
            };
            let dropped = drag.dropped.is_some();
            let number_in_use = inner
                .incoming
                .values()
                .any(|d| d.from == from && d.accepted.as_ref().is_some_and(|a| a.transfer_id == transfer_id));
            let accepted = match accepted {
                Ok(_) if number_in_use => Err(DragReason::Changed),
                Ok(_) if total_bytes > inner.limit_bytes(from) => Err(DragReason::Limit),
                other => other,
            };
            let accepted = match accepted {
                Ok(accepted) => accepted,
                Err(reason) => {
                    inner.note(from, drag_id, note::REFUSED, reason as u8);
                    self.end_in(inner, drag_id, TransferState::Failed);
                    return;
                }
            };
            self.transfers.insert(ui, name, total_bytes, from, TransferDirection::In, TransferState::Offered);
            inner.note(from, drag_id, note::ACCEPTED, 0);
            // A small drag is fetched at once, as a small copy is; a large one at the drop.
            let fetch = dropped || total_bytes <= PREFETCH_BYTES;
            if fetch {
                inner.note(from, drag_id, note::SEND, 0);
            }
            if let Some(drag) = inner.incoming.get_mut(&drag_id) {
                drag.accepted = Some(accepted);
                drag.state = if fetch { InState::Requested } else { InState::Listed };
            }
        });
    }

    fn on_note(self: &Arc<Self>, from: HostId, drag_id: u64, kind: u8, detail: u8) {
        self.with(|inner| {
            if !inner.knows(from) {
                return;
            }
            self.prune(inner);
            // A note counts only for a drag between this computer and its sender.
            if inner.outgoing.get(&drag_id).is_some_and(|d| d.peer == from) {
                match kind {
                    note::ACCEPTED => {
                        if let Some(drag) = inner.outgoing.get_mut(&drag_id) {
                            drag.accepted = true;
                        }
                    }
                    note::DROPPED => {
                        // Once per drag. The hand can let go before the receiver has looked at
                        // the list, so this may come before "accepted". Either way the drag must
                        // be accepted and its bytes asked for within the deadline.
                        if let Some(drag) = inner.outgoing.get_mut(&drag_id).filter(|d| d.dropped.is_none()) {
                            drag.dropped = Some(Instant::now());
                            let sent = matches!(drag.state, OutState::Sent);
                            self.arm_expiry(inner, if sent { inner.lifetime } else { inner.drop_deadline });
                        }
                    }
                    note::SEND => self.serve(inner, drag_id),
                    note::DONE => {
                        self.end_out(inner, drag_id, TransferState::Done);
                    }
                    note::CANCELLED => {
                        self.end_out(inner, drag_id, TransferState::Cancelled);
                    }
                    note::REFUSED | note::FAILED => {
                        tracing::debug!(%from, drag_id, kind, detail, "file drag ended by the receiver");
                        self.end_out(inner, drag_id, TransferState::Failed);
                    }
                    _ => {}
                }
            } else if inner.incoming.get(&drag_id).is_some_and(|d| d.from == from)
                && matches!(kind, note::WITHDRAWN | note::CANCELLED | note::FAILED)
            {
                let state = if kind == note::FAILED { TransferState::Failed } else { TransferState::Cancelled };
                self.end_in(inner, drag_id, state);
            }
        });
    }

    /// The hand let go here, in focus `epoch`: the files of the drag of that grant go to
    /// `Downloads/Seam`. Returns whether there was such a drag. Touches no disk on the calling thread.
    pub fn dropped_here(self: &Arc<Self>, epoch: u64) -> bool {
        if !self.any() {
            return false;
        }
        let (found, commit) = self.with_on_input(|inner| {
            self.prune(inner);
            let Some((&id, drag)) = inner.incoming.iter_mut().find(|(_, d)| d.epoch == epoch && d.dropped.is_none()) else {
                return (false, None);
            };
            drag.dropped = Some(Instant::now());
            let from = drag.from;
            let (mut ask, mut commit) = (false, None);
            match std::mem::replace(&mut drag.state, InState::Committing) {
                InState::Listed => {
                    drag.state = InState::Requested;
                    ask = true;
                }
                InState::Staged(staged) => commit = Some((id, staged)),
                other => drag.state = other,
            }
            inner.note(from, id, note::DROPPED, 1);
            if ask {
                inner.note(from, id, note::SEND, 0);
            }
            self.arm_expiry(inner, inner.drop_deadline);
            (true, commit.map(|c| (c, inner.runtime())))
        });
        // The caller may be the inject thread (a button came up): the move is made elsewhere.
        if let Some(((id, staged), runtime)) = commit {
            let drags = Arc::clone(self);
            off_thread(runtime, false, move || drop(drags.finish(id, staged)));
        }
        found
    }

    /// End a drag that was dragged here.
    pub fn cancel_incoming(&self, drag_id: u64) -> bool {
        self.with(|inner| self.cancel_incoming_locked(inner, drag_id, DragReason::Off))
    }

    /// The drags dragged to this computer.
    pub fn incoming(&self) -> Vec<DragView> {
        self.with(|inner| {
            inner
                .incoming
                .iter()
                .map(|(id, d)| DragView {
                    drag_id: *id,
                    peer: d.from,
                    epoch: d.epoch,
                    total_bytes: d.total_bytes,
                    file_count: d.file_count,
                    accepted: d.accepted.is_some(),
                    dropped: d.dropped.is_some(),
                    picture: d.picture.clone(),
                })
                .collect()
        })
    }

    /// The drags dragged from this computer.
    pub fn outgoing(&self) -> Vec<DragView> {
        self.with(|inner| {
            inner
                .outgoing
                .iter()
                .map(|(id, d)| DragView {
                    drag_id: *id,
                    peer: d.peer,
                    epoch: d.epoch,
                    total_bytes: d.total_bytes,
                    file_count: d.file_count,
                    accepted: d.accepted,
                    dropped: d.dropped.is_some(),
                    picture: None,
                })
                .collect()
        })
    }

    // --- The transfer slot ------------------------------------------------------------------

    /// A bulk transfer with a drag's number arrived from `from`. Taken only for a drag of that
    /// peer whose bytes were asked for and have not come yet, with exactly the announced list.
    pub(super) fn accept(
        self: &Arc<Self>,
        from: HostId,
        header: &BulkTransferHeader,
    ) -> Result<Option<Box<dyn BulkFileReceiver>>, String> {
        let BulkPayloadHeader::Files { entries, total_bytes } = &header.payload else {
            return Err("a file drag carries files".into());
        };
        let drag_id = self.with(|inner| {
            if !inner.knows(from) {
                return Err("file drag is off".to_string());
            }
            self.prune(inner);
            let Some((&id, drag)) = inner.incoming.iter_mut().find(|(_, d)| {
                d.from == from && d.accepted.as_ref().is_some_and(|a| a.transfer_id == header.transfer_id)
            }) else {
                return Err("no accepted file drag for this transfer".to_string());
            };
            if !matches!(drag.state, InState::Requested) {
                return Err("file drag was not asked for, or is served already".to_string());
            }
            let Some(accepted) = drag.accepted.clone() else {
                return Err("no accepted file drag for this transfer".to_string());
            };
            // The one transfer of this drag is this one, whatever it turns out to hold.
            drag.state = InState::Receiving(TransferCancel::default());
            Ok((id, accepted, drag.total_bytes, u64::from(inner.said()) * 1024 * 1024))
        })?;
        let (drag_id, accepted, announced, limit) = (drag_id.0, drag_id.1, drag_id.2, drag_id.3);
        // Compared outside the lock: the list may be ten thousand names long.
        if header.total_bytes != announced
            || *total_bytes != announced
            || entries.len() != accepted.entries.len()
            || !accepted
                .entries
                .iter()
                .zip(entries)
                .all(|(a, b)| a.rel_path == b.rel_path && a.is_dir == b.is_dir && a.size == b.size)
        {
            self.with(|inner| {
                if self.end_in(inner, drag_id, TransferState::Failed) {
                    inner.note(from, drag_id, note::FAILED, DragReason::Changed as u8);
                }
            });
            return Err("bulk manifest differs from the drag's announcement".to_string());
        }

        let prepared = (|| {
            let budget = InboundBytesGuard::try_reserve(&self.inbound_bytes, header.total_bytes, limit)?;
            fs::create_dir_all(&self.downloads_dir).map_err(|e| format!("failed to create downloads dir: {e}"))?;
            let dir = self.downloads_dir.join(format!(".seam-incoming-{}", Uuid::new_v4()));
            #[cfg(unix)]
            let created = {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(0o700).create(&dir)
            };
            #[cfg(not(unix))]
            let created = fs::create_dir(&dir);
            created.map_err(|e| format!("failed to create staging dir: {e}"))?;
            Ok::<_, String>((budget, dir))
        })();
        let (budget, dir) = match prepared {
            Ok(prepared) => prepared,
            Err(reason) => {
                self.with(|inner| {
                    inner.note(from, drag_id, note::FAILED, DragReason::DiskSpace as u8);
                    self.end_in(inner, drag_id, TransferState::Failed);
                });
                return Err(reason);
            }
        };
        self.transfers.mark_active(&accepted.ui);

        let mut top_level_order = Vec::new();
        for path in &accepted.paths {
            if let Some(first) = path.components().next() {
                let top = first.as_os_str().to_string_lossy().into_owned();
                if !top_level_order.contains(&top) {
                    top_level_order.push(top);
                }
            }
        }
        Ok(Some(Box::new(DragReceiver {
            drags: Arc::clone(self),
            drag_id,
            staged: Some(Staged {
                dir,
                top_level_order,
                paths: accepted.paths.clone(),
                is_dir: accepted.entries.iter().map(|e| e.is_dir).collect(),
                sizes: accepted.entries.iter().map(|e| e.size).collect(),
                hashes: vec![[0u8; 32]; accepted.entries.len()],
            }),
            current_file: None,
            unmarked: 0,
            _budget: budget,
        })))
    }

    /// The signal that stops the bulk stream of a drag's transfer.
    pub(super) fn inbound_cancel(&self, from: HostId, transfer_id: u64) -> TransferCancel {
        self.with(|inner| {
            inner
                .incoming
                .values()
                .filter(|d| d.from == from && d.accepted.as_ref().is_some_and(|a| a.transfer_id == transfer_id))
                .find_map(|d| match &d.state {
                    InState::Receiving(cancel) => Some(cancel.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    // The drag ended between the accept and this call.
                    let cancel = TransferCancel::default();
                    cancel.stop();
                    cancel
                })
        })
    }

    /// The bulk stream of a drag's transfer ended. A good end was handled by the receiver.
    pub(super) fn inbound_finished(&self, from: HostId, transfer_id: u64, result: &Result<(), String>) {
        let Err(reason) = result else {
            return;
        };
        self.with(|inner| {
            let Some(id) = inner
                .incoming
                .iter()
                .find(|(_, d)| d.from == from && d.accepted.as_ref().is_some_and(|a| a.transfer_id == transfer_id))
                .map(|(id, _)| *id)
            else {
                return;
            };
            let cancelled = reason == "transfer cancelled";
            let state = if cancelled { TransferState::Cancelled } else { TransferState::Failed };
            if self.end_in(inner, id, state) && !cancelled {
                inner.note(from, id, note::FAILED, DragReason::Link as u8);
            }
        });
    }

    /// All bytes of a drag are staged and verified. Dropped already: the caller commits them.
    /// Not yet: they wait in the table for the drop.
    fn staged(&self, id: u64, staged: Staged) -> Result<Option<Staged>, String> {
        self.with(|inner| {
            let live = inner
                .incoming
                .get_mut(&id)
                .filter(|d| matches!(&d.state, InState::Receiving(cancel) if !cancel.is_cancelled()));
            let Some(drag) = live else {
                inner.trash.push(staged.dir);
                return Err("cancelled file drag".to_string());
            };
            if drag.dropped.is_some() {
                drag.state = InState::Committing;
                Ok(Some(staged))
            } else {
                drag.state = InState::Staged(staged);
                Ok(None)
            }
        })
    }

    /// Move the staged files of a dropped drag into `Downloads/Seam`, as a paste does, and
    /// tell the sender. The clipboard is not touched.
    fn finish(&self, id: u64, staged: Staged) -> Result<(), String> {
        let result = commit_staged_roots(
            &staged.dir,
            &self.downloads_dir,
            &staged.top_level_order,
            &staged.paths,
            &staged.is_dir,
            &staged.sizes,
            &staged.hashes,
        );
        let _ = fs::remove_dir_all(&staged.dir);
        if let Ok(roots) = &result {
            // An identical file that already lay in the folder is kept in place of the staged
            // one, and it may carry no mark. What a drag brings is marked under its final name
            // too, whichever of the two files that is.
            for (rel, is_dir) in staged.paths.iter().zip(&staged.is_dir) {
                if !is_program_path(rel, *is_dir) {
                    continue;
                }
                let mut parts = rel.components();
                let Some(top) = parts.next().map(|c| c.as_os_str().to_string_lossy().into_owned()) else {
                    continue;
                };
                if let Some(root) = staged.top_level_order.iter().position(|t| *t == top).and_then(|at| roots.get(at)) {
                    let rest = parts.as_path();
                    let _ = mark_received(&if rest.as_os_str().is_empty() { root.clone() } else { root.join(rest) });
                }
            }
        }
        // The reason of a failed move names files: it stays here. A drag's errors carry no names.
        let result = result.map(|_| ()).map_err(|_| "could not move the dragged files into the folder".to_string());
        self.with(|inner| {
            let Some(from) = inner.incoming.get(&id).map(|d| d.from) else {
                return;
            };
            match &result {
                Ok(_) => {
                    inner.note(from, id, note::DONE, 1);
                    self.remove_in(inner, id, TransferState::Done);
                }
                Err(_) => {
                    inner.note(from, id, note::FAILED, DragReason::FileSystem as u8);
                    self.remove_in(inner, id, TransferState::Failed);
                }
            }
        });
        result
    }
}

/// Takes the bytes of one drag into a staging folder inside `Downloads/Seam`. Programs get the
/// origin mark as they are created, before their final name exists.
struct DragReceiver {
    drags: Arc<FileDrags>,
    drag_id: u64,
    /// `None` once the table owns the staging folder.
    staged: Option<Staged>,
    current_file: Option<File>,
    unmarked: usize,
    _budget: InboundBytesGuard,
}

impl DragReceiver {
    fn mark(&mut self, path: &Path, rel: &Path, is_dir: bool) {
        if is_program_path(rel, is_dir) && !matches!(mark_received(path), Ok(true)) {
            self.unmarked += 1;
        }
    }
}

impl Drop for DragReceiver {
    fn drop(&mut self) {
        self.current_file = None;
        if let Some(staged) = self.staged.take() {
            if let Err(err) = fs::remove_dir_all(&staged.dir) {
                tracing::warn!(error = %err, "failed to remove the staging folder of a file drag");
            }
        }
    }
}

impl BulkFileReceiver for DragReceiver {
    fn begin_entry(&mut self, entry_idx: usize, entry: &BulkFileEntry) -> Result<(), String> {
        let staged = self.staged.as_ref().ok_or_else(|| "file drag already staged".to_string())?;
        let rel = staged.paths.get(entry_idx).ok_or_else(|| "entry index out of bounds".to_string())?.clone();
        let target = staged.dir.join(&rel);
        self.current_file = None;
        if entry.is_dir {
            // The announced tree names every folder before what is in it.
            fs::create_dir(&target).map_err(|e| format!("failed to create staged dir: {e}"))?;
            self.mark(&target, &rel, true);
            return Ok(());
        }
        let file = File::create_new(&target).map_err(|e| format!("failed to create staged file: {e}"))?;
        self.mark(&target, &rel, false);
        self.current_file = Some(file);
        Ok(())
    }

    fn write_chunk(&mut self, data: &[u8]) -> Result<(), String> {
        self.current_file
            .as_mut()
            .ok_or_else(|| "write_chunk without active file".to_string())?
            .write_all(data)
            .map_err(|e| format!("failed to write staged file chunk: {e}"))
    }

    fn finish_entry(&mut self, entry_idx: usize, blake3: [u8; 32]) -> Result<(), String> {
        if let Some(mut file) = self.current_file.take() {
            file.flush().map_err(|e| format!("failed to flush staged file: {e}"))?;
        }
        if let Some(slot) = self.staged.as_mut().and_then(|s| s.hashes.get_mut(entry_idx)) {
            *slot = blake3;
        }
        Ok(())
    }

    fn commit(mut self: Box<Self>) -> Result<(), String> {
        self.current_file = None;
        if self.unmarked > 0 {
            // No names: only how many, and only once per drag.
            tracing::info!(count = self.unmarked, "this disk keeps no origin mark for received programs");
        }
        let staged = self.staged.take().ok_or_else(|| "file drag already staged".to_string())?;
        match self.drags.staged(self.drag_id, staged)? {
            None => Ok(()),
            Some(staged) => self.drags.finish(self.drag_id, staged),
        }
    }

    fn abort(self: Box<Self>) {}
}

impl ClipboardManager {
    /// The table of file drags and what each peer announced about them.
    pub fn file_drags(&self) -> &Arc<FileDrags> {
        &self.drags
    }

    /// `options.fileDrag`. The limit is the clipboard's "Max file size".
    pub fn set_file_drag(&self, on: bool) {
        let limit_mb = self.state.lock().unwrap_or_else(|e| e.into_inner()).max_file_mb;
        self.drags.configure(Some(on), limit_mb);
    }
}
