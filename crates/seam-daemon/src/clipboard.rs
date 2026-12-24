//! Daemon clipboard synchronization coordinator, transfer progress tracker (throttled ≤ 4/s,
//! ~10 s retention for done/failed entries), and safe Downloads/Seam file staging receiver.

pub mod disk_space;
pub mod file_drag;
mod file_offer;
mod history;
use history::{CopyMark, HistoryKeeper, ReceivedMark};
use file_drag::{is_drag_transfer, FileDrags};
use file_offer::{outbound_ui, LocalFiles, PartialOffer, RemoteFiles, PREFETCH_BYTES};

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use seam_clipboard::history::HistorySource;
use seam_clipboard::{
    commit_staged_dir_dedup, commit_staged_file_dedup, default_downloads_dir, sanitize_entry_name,
    validate_and_sanitize_rel_path, validate_png_bytes, ClipboardBackend, ClipboardContent,
    MAX_INLINE_CLIPBOARD_BYTES,
};
use seam_net::bulk::{
    BulkFileEntry, BulkFileReceiver, BulkHandler, BulkNode, BulkNoiseAuth, BulkPayloadHeader,
    BulkTransferHeader, OutboundFileSource, OutboundFileSpec, TransferCancel,
    MAX_BULK_FILES_PER_TRANSFER,
};
use seam_core::{next_wire_counter, wire_counter_valid};
use seam_net::sanitize_name;
use seam_proto::{clipboard_meta_precedes, ClipboardKind, ClipboardMeta, HostId, Message};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::types::{EngineEvent, TransferDirection, TransferSnapshot, TransferState};

/// BLAKE3 identity of inline bytes or the metadata of a file selection.
pub type ContentId = [u8; 32];

/// Minimum interval between progress-only `EngineEvent::SnapshotChanged` notifications (≤ 4/s).
pub const PROGRESS_EVENT_MIN_INTERVAL: Duration = Duration::from_millis(250);

/// Duration to retain `done` / `failed` / `cancelled` transfers in `Snapshot.transfers` so the UI
/// always sees completion (~10 s).
pub const FINISHED_TRANSFER_RETENTION: Duration = Duration::from_secs(10);

/// Maximum number of completed/terminal transfer entries kept simultaneously in
/// [`TransferTracker`] (oldest terminal entries are pruned immediately once exceeded).
pub const MAX_FINISHED_TRANSFERS: usize = 10;

/// Maximum clipboard Lamport sequence accepted over the network (prevents `u64::MAX` LWW lockouts
/// and `+ 1` overflow panics).
pub const MAX_WIRE_SEQ: u64 = u64::MAX / 2;

/// Maximum total attempts for pushing the same `(peer, content_id)` before giving up permanently.
pub const MAX_TRANSFER_ATTEMPTS: u32 = 3;

/// Initial backoff after a transient outbound push failure (doubles on each subsequent attempt).
pub const INITIAL_RETRY_BACKOFF: Duration = Duration::from_secs(2);

/// Maximum transfer entries retained simultaneously in [`TransferTracker`].
const MAX_TRACKED_TRANSFERS: usize = seam_net::MAX_SPACE_MEMBERS
    + seam_net::bulk::MAX_CONCURRENT_BULK_CONNECTIONS
    + MAX_FINISHED_TRANSFERS;

/// Maximum sanitized byte length of a clipboard transfer summary name.
const MAX_SUMMARY_NAME_LEN: usize = 128;

/// Sliding window for per-peer clipboard offer rate limiting.
const OFFER_RATE_WINDOW: Duration = Duration::from_secs(10);

/// Maximum clipboard offers (`ClipboardOffer` / `ClipboardFileOffer`) accepted per peer per
/// [`OFFER_RATE_WINDOW`].
const MAX_OFFERS_PER_WINDOW: usize = 30;

/// Inline images at or above this threshold (1 MiB) are surfaced in `Snapshot.transfers`.
const TRACKED_INLINE_IMAGE_MIN_BYTES: u64 = 1024 * 1024;

type SendPeerFn = Arc<dyn Fn(HostId, Message) -> bool + Send + Sync>;
type BroadcastFn = Arc<dyn Fn(&Message) + Send + Sync>;

struct TrackedTransfer {
    id: String,
    name: String,
    bytes: u64,
    total: u64,
    peer: HostId,
    direction: TransferDirection,
    state: TransferState,
    order: u64,
    finished_at: Option<Instant>,
}

struct TransferTrackerInner {
    entries: HashMap<String, TrackedTransfer>,
    next_order: u64,
    last_progress_emit: Option<Instant>,
    retention: Duration,
    min_progress_interval: Duration,
}

impl TransferTrackerInner {
    /// Expire finished entries past the retention window and cap remaining finished entries to
    /// [`MAX_FINISHED_TRANSFERS`] (evicting oldest terminal entries first).
    fn prune_finished(&mut self, now: Instant) -> bool {
        let retention = self.retention;
        let before = self.entries.len();
        self.entries.retain(|_, e| match e.finished_at {
            Some(done_at) => now.duration_since(done_at) < retention,
            None => true,
        });
        loop {
            let finished_count = self
                .entries
                .values()
                .filter(|e| e.finished_at.is_some())
                .count();
            if finished_count <= MAX_FINISHED_TRANSFERS {
                break;
            }
            let oldest_key = self
                .entries
                .iter()
                .filter(|(_, e)| e.finished_at.is_some())
                .min_by_key(|(_, e)| e.order)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest_key {
                self.entries.remove(&key);
            } else {
                break;
            }
        }
        self.entries.len() < before
    }
}

/// Tracks active and recently-finished clipboard transfers with throttled progress notifications
/// (≤ 4/s) and guaranteed immediate notifications on every state transition (`queued` / `active` /
/// `done` / `failed` / `cancelled`).
pub struct TransferTracker {
    inner: Mutex<TransferTrackerInner>,
    events_tx: broadcast::Sender<EngineEvent>,
}

impl TransferTracker {
    pub fn new(events_tx: broadcast::Sender<EngineEvent>) -> Self {
        Self::with_timing(
            events_tx,
            FINISHED_TRANSFER_RETENTION,
            PROGRESS_EVENT_MIN_INTERVAL,
        )
    }

    pub fn with_timing(
        events_tx: broadcast::Sender<EngineEvent>,
        retention: Duration,
        min_progress_interval: Duration,
    ) -> Self {
        Self {
            inner: Mutex::new(TransferTrackerInner {
                entries: HashMap::new(),
                next_order: 1,
                last_progress_emit: None,
                retention,
                min_progress_interval,
            }),
            events_tx,
        }
    }

    /// Show a clipboard problem to the user that has no transfer row to carry it.
    fn report_error(&self, message: String) {
        let _ = self.events_tx.send(EngineEvent::Error(message));
    }

    /// Record a new transfer starting in `state` (`Queued` or `Active`) and immediately notify
    /// subscribers.
    pub fn insert(
        &self,
        id: String,
        name: String,
        total: u64,
        peer: HostId,
        direction: TransferDirection,
        state: TransferState,
    ) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            inner.prune_finished(now);
            while inner.entries.len() >= MAX_TRACKED_TRANSFERS && !inner.entries.contains_key(&id) {
                let evict_key = inner
                    .entries
                    .iter()
                    .filter(|(_, e)| e.finished_at.is_some())
                    .min_by_key(|(_, e)| e.order)
                    .or_else(|| inner.entries.iter().min_by_key(|(_, e)| e.order))
                    .map(|(k, _)| k.clone());
                if let Some(key) = evict_key {
                    inner.entries.remove(&key);
                } else {
                    break;
                }
            }
            let order = inner.next_order;
            inner.next_order = inner.next_order.saturating_add(1);
            let safe_name = sanitize_name(&name, MAX_SUMMARY_NAME_LEN, "Transfer");
            inner.entries.insert(
                id.clone(),
                TrackedTransfer {
                    id,
                    name: safe_name,
                    bytes: 0,
                    total,
                    peer,
                    direction,
                    state,
                    order,
                    finished_at: None,
                },
            );
            inner.last_progress_emit = Some(now);
        }
        let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
    }

    /// Transition an existing non-terminal transfer to `Active` and immediately notify subscribers.
    pub fn mark_active(&self, id: &str) {
        let changed = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = inner.entries.get_mut(id) {
                if !entry.state.is_terminal() && entry.state != TransferState::Active {
                    entry.state = TransferState::Active;
                    inner.last_progress_emit = Some(Instant::now());
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
        }
    }

    /// Update transfer byte progress, throttling `SnapshotChanged` events to ≤ 4/s.
    /// Returns `true` if a `SnapshotChanged` event was emitted.
    pub fn update_progress(&self, id: &str, bytes: u64, total: u64) -> bool {
        let should_emit = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let min_interval = inner.min_progress_interval;
            let Some(entry) = inner.entries.get_mut(id) else {
                return false;
            };
            if entry.state.is_terminal() {
                return false;
            }
            entry.bytes = bytes.min(total);
            entry.total = total;
            if entry.state == TransferState::Queued {
                entry.state = TransferState::Active;
            }
            let now = Instant::now();
            let emit = inner
                .last_progress_emit
                .is_none_or(|prev| now.duration_since(prev) >= min_interval);
            if emit {
                inner.last_progress_emit = Some(now);
            }
            emit
        };
        if should_emit {
            let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
        }
        should_emit
    }

    /// Transition a transfer to a terminal state (`Done`, `Failed`, or `Cancelled`), immediately
    /// emit `SnapshotChanged`, prune finished entries beyond [`MAX_FINISHED_TRANSFERS`], and
    /// retain the entry for `FINISHED_TRANSFER_RETENTION` (~10 s). Idempotent once terminal.
    pub fn finish_with_state(&self, id: &str, terminal: TransferState) {
        debug_assert!(terminal.is_terminal());
        let changed = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let updated = if let Some(entry) = inner.entries.get_mut(id) {
                if entry.state.is_terminal() {
                    false
                } else {
                    if terminal == TransferState::Done {
                        entry.bytes = entry.total;
                    }
                    entry.state = terminal;
                    entry.finished_at = Some(now);
                    inner.last_progress_emit = Some(now);
                    true
                }
            } else {
                false
            };
            if updated {
                inner.prune_finished(now);
            }
            updated
        };
        if changed {
            let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
        }
    }

    /// Mark a transfer as `Done` (or `Failed`), immediately emit `SnapshotChanged`, and retain
    /// the entry for `FINISHED_TRANSFER_RETENTION` (~10 s).
    pub fn finish(&self, id: &str, ok: bool) {
        self.finish_with_state(
            id,
            if ok {
                TransferState::Done
            } else {
                TransferState::Failed
            },
        );
    }

    /// Transition every non-terminal (`Queued` / `Active`) transfer involving `peer` into
    /// `terminal` (`Cancelled` or `Failed`), preventing leaked active rows on disconnect.
    pub fn finish_active_for_peer(&self, peer: HostId, terminal: TransferState) {
        debug_assert!(terminal.is_terminal());
        let changed = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let mut any = false;
            for entry in inner.entries.values_mut() {
                if entry.peer == peer && !entry.state.is_terminal() {
                    entry.state = terminal;
                    entry.finished_at = Some(now);
                    any = true;
                }
            }
            if any {
                inner.last_progress_emit = Some(now);
                inner.prune_finished(now);
            }
            any
        };
        if changed {
            let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
        }
    }

    /// Remove finished entries older than the retention window (or beyond [`MAX_FINISHED_TRANSFERS`]).
    /// Returns `true` if any were pruned.
    pub fn prune_expired(&self) -> bool {
        let pruned = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.prune_finished(Instant::now())
        };
        if pruned {
            let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
        }
        pruned
    }

    /// Clear all transfers (e.g. when leaving a Space).
    pub fn clear(&self) {
        let had_any = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let had = !inner.entries.is_empty();
            inner.entries.clear();
            had
        };
        if had_any {
            let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
        }
    }

    /// Snapshot active and recently-finished transfers sorted newest-first.
    pub fn snapshot(&self) -> Vec<TransferSnapshot> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.prune_finished(Instant::now());
        let mut items: Vec<&TrackedTransfer> = inner.entries.values().collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.order));
        items
            .into_iter()
            .map(|e| TransferSnapshot {
                id: e.id.clone(),
                name: e.name.clone(),
                bytes: e.bytes,
                total: e.total,
                peer: e.peer,
                direction: e.direction,
                state: e.state,
            })
            .collect()
    }
}

struct ActiveOutbound {
    transfer_id: u64,
    ui_id: Option<String>,
    content_id: ContentId,
    cancel: TransferCancel,
}

struct ActiveInbound {
    cancel: TransferCancel,
    transfer_id: u64,
    seq: u64,
    ui_id: Option<String>,
}

struct FailureRecord {
    attempts: u32,
    next_retry_at: Instant,
}

struct ClipboardState {
    local_id: HostId,
    downloads_dir: PathBuf,
    enabled: bool,
    max_file_mb: u32,
    lamport_seq: u64,
    latest_offer: Option<ClipboardMeta>,
    local_files: Option<LocalFiles>,
    remote_files: Option<RemoteFiles>,
    partial_offers: HashMap<HostId, PartialOffer>,
    peers: HashSet<HostId>,
    waiting: HashMap<HostId, u64>,
    local_content: Option<(u64, ContentId, Arc<ClipboardContent>)>,
    /// What the other computers are told about `local_content`: private when it carries the mark
    /// of a password manager.
    local_mark: CopyMark,
    /// Fingerprints (wire + committed local) of the most recently applied remote clipboard write,
    /// suppressing OS echo notifications even when the OS bumps sequence/changeCount.
    suppressed_content_ids: HashSet<ContentId>,
    /// Fingerprint of the most recently accepted local clipboard change (prevents spurious OS
    /// change events from bumping `lamport_seq` or re-broadcasting identical content).
    last_local_content_id: Option<ContentId>,
    /// Paths of the last local file copy that could not be offered, so repeated change
    /// notifications for the same copy raise one error.
    rejected_file_paths: Option<Vec<PathBuf>>,
    /// Per-peer last content ID successfully delivered to or received from that peer.
    /// Persists across brief disconnects so identical content is never re-pushed.
    peer_delivered: HashMap<HostId, ContentId>,
    /// Bounded retry + exponential backoff state per `(peer, content_id)`.
    peer_failures: HashMap<(HostId, ContentId), FailureRecord>,
    /// At most one active outbound transfer per peer; newer content cancels the previous one.
    active_outbound: HashMap<HostId, ActiveOutbound>,
    /// At most one active inbound file transfer per peer.
    active_inbound: HashMap<HostId, ActiveInbound>,
    // A control cancellation can arrive before the independently dialled bulk header.
    cancelled_inbound: HashMap<HostId, u64>,
    /// Per-peer sliding-window timestamps for inbound clipboard offer rate limiting.
    offer_rate: HashMap<HostId, VecDeque<Instant>>,
    max_push_attempts: u32,
    initial_retry_backoff: Duration,
    last_applied_seq: u64,
    bulk: Option<Arc<BulkNode>>,
    send_peer: Option<SendPeerFn>,
    broadcast: Option<BroadcastFn>,
    /// File drags have a table and a lock of their own: see `file_drag.rs`.
    drags: Arc<FileDrags>,
}

impl ClipboardState {
    fn suppress_outbound(&mut self, peer: HostId) {
        if let Some(active) = self.active_outbound.get(&peer) {
            self.peer_failures.insert(
                (peer, active.content_id),
                FailureRecord {
                    attempts: self.max_push_attempts,
                    next_retry_at: Instant::now(),
                },
            );
        }
    }

    fn max_file_bytes(&self) -> u64 {
        u64::from(self.max_file_mb).saturating_mul(1024 * 1024)
    }

    fn seq_anchor(&self) -> u64 {
        self.lamport_seq.max(self.last_applied_seq)
    }

    fn is_valid_wire_seq(&self, seq: u64) -> bool {
        wire_counter_valid(seq, self.seq_anchor(), MAX_WIRE_SEQ)
    }

    fn next_seq(&mut self) -> u64 {
        self.lamport_seq = next_wire_counter(self.lamport_seq, MAX_WIRE_SEQ);
        self.lamport_seq
    }

    fn allow_offer_from(&mut self, from: HostId) -> bool {
        let now = Instant::now();
        let history = self.offer_rate.entry(from).or_default();
        while history
            .front()
            .is_some_and(|&t| now.saturating_duration_since(t) >= OFFER_RATE_WINDOW)
        {
            history.pop_front();
        }
        if history.len() >= MAX_OFFERS_PER_WINDOW {
            return false;
        }
        history.push_back(now);
        true
    }

    fn cancel_all_outbound(&mut self) -> Vec<String> {
        let mut ui_ids = Vec::new();
        for (_, active) in self.active_outbound.drain() {
            active.cancel.stop();
            if let Some(ui_id) = active.ui_id {
                ui_ids.push(ui_id);
            }
        }
        ui_ids
    }
}

/// Coordinates clipboard monitoring, file promises, bulk delivery, staging and transfer snapshots.
pub struct ClipboardManager {
    local_id: HostId,
    locally_focused: AtomicBool,
    prefetch_pending: AtomicBool,
    backend: Arc<dyn ClipboardBackend>,
    state: Arc<Mutex<ClipboardState>>,
    transfers: Arc<TransferTracker>,
    active_inbound_bytes: Arc<AtomicU64>,
    next_transfer_id: Arc<AtomicU64>,
    /// Lock-free fast-path hint checked on focus switches: `true` only when `enabled == true`
    /// and this host currently holds a local clipboard offer eligible to push.
    has_pending_local_offer: Arc<AtomicBool>,
    history: Arc<HistoryKeeper>,
    /// Held while received content or a history item goes to the system clipboard, so two such
    /// writes cannot end up in another order than their bookkeeping. Never taken by the watcher
    /// callback, which may run inside such a write, or by input threads.
    write_order: Arc<Mutex<()>>,
    drags: Arc<FileDrags>,
}

impl ClipboardManager {
    pub fn new(
        local_id: HostId,
        backend: Arc<dyn ClipboardBackend>,
        downloads_dir: Option<PathBuf>,
        enabled: bool,
        max_file_mb: u32,
        events_tx: broadcast::Sender<EngineEvent>,
    ) -> Arc<Self> {
        let downloads_dir = downloads_dir.unwrap_or_else(default_downloads_dir);
        // A staging directory's modification time does not advance while a long transfer writes
        // into it, and a second process (seam-cli, a test) may start beside a running app. Only
        // directories untouched for a day are treated as orphans.
        let now = std::time::SystemTime::now();
        let startup_cutoff = now.checked_sub(std::time::Duration::from_secs(24 * 60 * 60)).unwrap_or(now);
        seam_net::sweep_stale_incoming_dirs(&downloads_dir, startup_cutoff);
        let transfers = Arc::new(TransferTracker::new(events_tx.clone()));
        let drags = FileDrags::new(downloads_dir.clone(), Arc::clone(&transfers), max_file_mb);
        Arc::new(Self {
            local_id,
            locally_focused: AtomicBool::new(false),
            prefetch_pending: AtomicBool::new(false),
            backend,
            state: Arc::new(Mutex::new(ClipboardState {
                local_id,
                downloads_dir,
                enabled,
                max_file_mb,
                lamport_seq: 0,
                latest_offer: None,
                local_files: None,
                remote_files: None,
                partial_offers: HashMap::new(),
                waiting: HashMap::new(),
                peers: HashSet::new(),
                local_content: None,
                local_mark: CopyMark::Ordinary,
                suppressed_content_ids: HashSet::new(),
                last_local_content_id: None,
                rejected_file_paths: None,
                peer_delivered: HashMap::new(),
                peer_failures: HashMap::new(),
                active_outbound: HashMap::new(),
                active_inbound: HashMap::new(),
                cancelled_inbound: HashMap::new(),
                offer_rate: HashMap::new(),
                max_push_attempts: MAX_TRANSFER_ATTEMPTS,
                initial_retry_backoff: INITIAL_RETRY_BACKOFF,
                last_applied_seq: 0,
                bulk: None,
                send_peer: None,
                broadcast: None,
                drags: Arc::clone(&drags),
            })),
            history: Arc::new(HistoryKeeper::new(events_tx)),
            write_order: Arc::default(),
            transfers,
            drags,
            active_inbound_bytes: Arc::new(AtomicU64::new(0)),
            next_transfer_id: Arc::new(AtomicU64::new(1)),
            has_pending_local_offer: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Notify the bulk transport that interactive input is active so outbound clipboard/file
    /// transfers pace themselves and never compete with Wi-Fi airtime for pointer/keyboard events.
    /// Non-blocking (`try_lock`); safe to call on high-priority input/inject threads.
    #[inline]
    pub fn notify_input_activity(&self) {
        if let Ok(st) = self.state.try_lock() {
            if let Some(ref bulk) = st.bulk {
                bulk.notify_input_activity();
            }
        }
    }

    /// Cumulative outbound bulk wire bytes sent to `peer_id`, for the link diagnostics log.
    /// Never waits: `None` when the clipboard state is busy, so the caller keeps its last value.
    pub(crate) fn try_peer_bulk_tx_bytes(&self, peer_id: HostId) -> Option<u64> {
        let st = match self.state.try_lock() {
            Ok(st) => st,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        Some(st.bulk.as_ref().map_or(0, |b| b.peer_tx_bytes(peer_id)))
    }

    /// Start the OS clipboard watcher (best-effort; errors are logged and non-fatal).
    pub fn start_watching(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        if let Err(err) = self.backend.start_watch(Box::new(move || {
            mgr.on_local_clipboard_changed();
        })) {
            tracing::warn!(error = %err, "failed to start OS clipboard watcher");
        }
    }

    /// Update `clipboardSync` and `clipboardMaxFileMb` options live.
    pub fn set_options(&self, enabled: bool, max_file_mb: u32) {
        if !enabled {
            self.withdraw_local_files();
        }
        let (cancelled_ui, bulk_rt) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.enabled = enabled;
            st.max_file_mb = max_file_mb;
            let has_offer = enabled && st.local_content.is_some();
            self.has_pending_local_offer
                .store(has_offer, Ordering::Release);
            let cancelled = if !enabled {
                st.retire_files(&self.transfers, "Clipboard sync disabled");
                st.partial_offers.clear();
                st.cancel_all_outbound()
            } else {
                Vec::new()
            };
            let rt = st.bulk.as_ref().map(|b| b.runtime_handle().clone());
            (cancelled, rt)
        };
        if !cancelled_ui.is_empty() {
            for ui_id in cancelled_ui {
                self.transfers
                    .finish_with_state(&ui_id, TransferState::Cancelled);
            }
            if let Some(rt) = bulk_rt {
                schedule_transfer_expiry(Arc::clone(&self.transfers), rt);
            }
        }
        // The same limit counts for dragged files. Nothing is sent while dragging is off.
        self.drags.configure(None, max_file_mb);
    }

    /// Start the separate low-priority [`BulkNode`] when entering or restoring a Space.
    pub fn on_space_started(
        self: &Arc<Self>,
        auth: BulkNoiseAuth,
        bind_addr: Option<SocketAddr>,
        preferred_port: u16,
        send_peer: SendPeerFn,
        broadcast: BroadcastFn,
    ) -> Result<()> {
        let local_id = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_id;

        let handler = Arc::new(DaemonBulkHandler {
            backend: Arc::clone(&self.backend),
            state: Arc::clone(&self.state),
            transfers: Arc::clone(&self.transfers),
            active_inbound_bytes: Arc::clone(&self.active_inbound_bytes),
            has_pending_local_offer: Arc::clone(&self.has_pending_local_offer),
            history: Arc::clone(&self.history),
            write_order: Arc::clone(&self.write_order),
        });

        let bulk = Arc::new(BulkNode::start(
            local_id,
            auth,
            bind_addr,
            preferred_port,
            handler,
        )?);
        tracing::info!(addr = %bulk.local_addr(), "clipboard bulk TCP listener started");

        let old_bulk = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = st.cancel_all_outbound();
            st.retire_files(&self.transfers, "Clipboard source offline");
            st.partial_offers.clear();
            st.peers.clear();
            st.active_inbound.clear();
            st.cancelled_inbound.clear();
            st.peer_delivered.clear();
            st.peer_failures.clear();
            st.suppressed_content_ids.clear();
            st.last_local_content_id = None;
            st.send_peer = Some(send_peer);
            st.broadcast = Some(broadcast);
            self.drags.set_bulk(Some(Arc::clone(&bulk)));
            st.bulk.replace(bulk)
        };
        if let Some(old) = old_bulk {
            old.shutdown();
        }
        self.history.set_in_space(true);
        Ok(())
    }

    /// Update the Space's bulk Noise credentials if keys rotate.
    pub fn update_bulk_auth(&self, auth: BulkNoiseAuth) {
        let bulk = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bulk
            .clone();
        if let Some(b) = bulk {
            b.update_auth(auth);
        }
    }

    /// Shut down the bulk TCP listener and clear per-Space state when leaving a Space.
    pub fn on_space_stopped(&self) {
        self.history.set_in_space(false);
        self.prefetch_pending.store(false, Ordering::Release);
        self.locally_focused.store(false, Ordering::Release);
        self.has_pending_local_offer.store(false, Ordering::Release);
        let old_bulk = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = st.cancel_all_outbound();
            st.retire_files(&self.transfers, "Clipboard source offline");
            st.partial_offers.clear();
            st.peers.clear();
            st.active_inbound.clear();
            st.cancelled_inbound.clear();
            st.send_peer = None;
            st.broadcast = None;
            st.peer_delivered.clear();
            st.peer_failures.clear();
            st.suppressed_content_ids.clear();
            st.last_local_content_id = None;
            st.latest_offer = None;
            st.local_content = None;
            st.bulk.take()
        };
        self.drags.set_bulk(None);
        if let Some(b) = old_bulk {
            b.shutdown();
        }
        self.transfers.clear();
    }

    /// Register a newly authenticated main-link peer on the bulk listener, advertise our bulk
    /// endpoint & per-peer token over the main link, and announce any existing local clipboard
    /// offer metadata.
    pub fn on_peer_connected(
        &self,
        peer_id: HostId,
        peer_addr: SocketAddr,
        expected_static_pub: Option<[u8; 32]>,
    ) {
        self.register_peer(peer_id, peer_addr, expected_static_pub, None);
    }

    pub(crate) fn register_peer(
        &self,
        peer_id: HostId,
        peer_addr: SocketAddr,
        expected_static_pub: Option<[u8; 32]>,
        link: Option<seam_net::PeerHandle>,
    ) {
        let (bulk_opt, send_opt, current_offer, files) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.peers.insert(peer_id);
            let offer = if st.enabled {
                st.latest_offer
                    .as_ref()
                    .filter(|m| m.origin == st.local_id)
                    .cloned()
            } else {
                None
            };
            (
                st.bulk.clone(),
                st.send_peer.clone(),
                offer,
                st.local_files.clone(),
            )
        };

        if let (Some(bulk), Some(send_peer)) = (bulk_opt, send_opt) {
            let token = bulk.register_peer(peer_id, peer_addr, expected_static_pub);
            if let Some(link) = link {
                bulk.set_peer_link(link);
            }
            let port = bulk.local_port();
            send_peer(peer_id, Message::ClipboardBulkEndpoint { port, token });
            if let Some(meta) = current_offer {
                if let Some(files) = files {
                    self.announce_files(peer_id, &files, &meta, &send_peer);
                } else {
                    send_peer(peer_id, Message::ClipboardOffer(meta));
                }
            }
        }
    }

    /// Revoke a peer's bulk credentials on disconnect/removal and abort active transfers.
    ///
    /// Deliberately preserves `peer_delivered[peer_id]` so brief reconnects do NOT re-push
    /// content that was already delivered to that peer.
    pub fn on_peer_disconnected(&self, peer_id: HostId) {
        self.drags.peer_gone(peer_id);
        let bulk = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = st.active_outbound.remove(&peer_id) {
                active.cancel.stop();
            }
            if let Some(active) = st.active_inbound.remove(&peer_id) {
                active.cancel.stop();
            }
            st.peers.remove(&peer_id);
            st.waiting.remove(&peer_id);
            st.partial_offers.remove(&peer_id);
            if st.remote_files.as_ref().is_some_and(|f| f.from == peer_id) {
                let remote = st.remote_files.take().unwrap();
                remote.promise.fail("Clipboard source offline");
                self.transfers.finish_with_state(
                    &DaemonBulkHandler::inbound_ui_id(peer_id, remote.transfer_id),
                    TransferState::SourceOffline,
                );
            }
            // The peer may come back restarted, with its sequence counter at zero again. Its last
            // offer is gone with it, so it must not outrank what the peer copies next. With no
            // current offer left there is no order to protect either. Our own counter keeps its
            // height, and a connected origin re-announces its offer to the returning peer.
            if st
                .latest_offer
                .as_ref()
                .is_some_and(|m| m.origin == peer_id)
            {
                st.latest_offer = None;
            }
            if st.latest_offer.is_none() {
                st.last_applied_seq = 0;
            }
            st.cancelled_inbound.remove(&peer_id);
            st.bulk.clone()
        };
        if let Some(ref b) = bulk {
            b.unregister_peer(peer_id);
        }
        self.transfers
            .finish_active_for_peer(peer_id, TransferState::Cancelled);
        if let Some(b) = bulk {
            schedule_transfer_expiry(Arc::clone(&self.transfers), b.runtime_handle().clone());
        }
    }

    /// Handle incoming clipboard control messages (`ClipboardBulkEndpoint`, `ClipboardOffer`)
    /// received over the authenticated main TCP link.
    pub fn on_message(self: &Arc<Self>, from: HostId, msg: Message) {
        match msg {
            msg @ (Message::FileDragOffer { .. }
            | Message::FileDragPicture { .. }
            | Message::FileDragNote { .. }) => self.drags.on_message(from, msg),
            Message::ClipboardFileOffer {
                meta,
                content_id,
                transfer_id,
                offset,
                last,
                entries,
            } => {
                self.receive_files(from, meta, content_id, transfer_id, offset, last, entries);
            }
            Message::ClipboardFileUnavailable {
                origin,
                transfer_id,
            } => {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if origin == from {
                    if let Some(f) = &st.remote_files {
                        if (f.from, f.transfer_id) == (from, transfer_id) {
                            f.promise
                                .fail("Clipboard source can no longer provide this offer");
                            self.transfers.finish_with_state(
                                &DaemonBulkHandler::inbound_ui_id(from, transfer_id),
                                TransferState::Failed,
                            );
                        }
                    }
                } else if origin == st.local_id && st.waiting.get(&from) == Some(&transfer_id) {
                    st.waiting.remove(&from);
                    self.transfers
                        .finish_with_state(&outbound_ui(from, transfer_id), TransferState::Failed);
                }
            }
            Message::ClipboardFileRequest { seq, transfer_id } => {
                let unavailable = {
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let current = st.enabled && st.latest_offer.as_ref().is_some_and(|m| m.seq == seq && m.origin == st.local_id)
                        && (st.waiting.get(&from) == Some(&transfer_id) || st.active_outbound.get(&from).is_some_and(|a| a.transfer_id == transfer_id));
                    if current { None } else { st.send_peer.clone() }
                };
                if let Some(send) = unavailable {
                    send(from, Message::ClipboardFileUnavailable { origin: self.local_id, transfer_id });
                } else {
                    self.push_to(from, Some((seq, transfer_id)));
                }
            }
            Message::ClipboardCancel {
                origin,
                transfer_id,
                ack,
            } => {
                let ui = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let outbound = origin == st.local_id;
                    if !outbound && origin != from {
                        return;
                    }
                    if !ack && outbound && st.waiting.get(&from) == Some(&transfer_id) {
                        st.waiting.remove(&from);
                        self.transfers.finish_with_state(
                            &outbound_ui(from, transfer_id),
                            TransferState::Cancelled,
                        );
                    }
                    if !ack && !outbound
                        && st
                            .remote_files
                            .as_ref()
                            .is_some_and(|f| (f.from, f.transfer_id) == (from, transfer_id))
                    {
                        st.remote_files
                            .as_ref()
                            .unwrap()
                            .promise
                            .fail("Clipboard transfer cancelled by source");
                        self.transfers.finish_with_state(
                            &DaemonBulkHandler::inbound_ui_id(from, transfer_id),
                            TransferState::Cancelled,
                        );
                    }
                    let active = if outbound {
                        st.active_outbound
                            .get(&from)
                            .filter(|a| a.transfer_id == transfer_id)
                            .map(|a| (a.cancel.clone(), a.ui_id.clone()))
                    } else {
                        if !ack {
                            let watermark = st.cancelled_inbound.entry(from).or_default();
                            *watermark = (*watermark).max(transfer_id);
                        }
                        st.active_inbound
                            .get(&from)
                            .filter(|a| a.transfer_id == transfer_id)
                            .map(|a| (a.cancel.clone(), a.ui_id.clone()))
                    };
                    active.and_then(|(cancel, ui)| {
                        if ack && !cancel.is_cancelled() {
                            return None;
                        }
                        if outbound && !ack {
                            st.suppress_outbound(from);
                        }
                        cancel.stop();
                        ui
                    })
                };
                if let Some(id) = ui {
                    self.transfers
                        .finish_with_state(&id, TransferState::Cancelled);
                }
                if !ack {
                    self.send_cancel(from, origin, transfer_id, true);
                }
            }
            Message::ClipboardBulkEndpoint { port, token } => {
                let bulk = self
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .bulk
                    .clone();
                if let Some(b) = bulk {
                    b.set_peer_endpoint(from, port, token);
                }
            }
            Message::ClipboardOffer(mut meta) => {
                // Only accept offers claiming to originate from the authenticated sender `from`
                // with bounded sequence numbers.
                if meta.origin != from {
                    tracing::warn!(
                        %from,
                        claimed_origin = %meta.origin,
                        "ignoring ClipboardOffer with mismatched origin"
                    );
                    return;
                }
                if meta.seq == 0 || meta.seq >= MAX_WIRE_SEQ {
                    tracing::warn!(%from, seq = meta.seq, "ignoring ClipboardOffer with out-of-range seq");
                    return;
                }
                meta.summary_name =
                    sanitize_name(&meta.summary_name, MAX_SUMMARY_NAME_LEN, "Clipboard");
                let (cancelled_ui, bulk_rt) = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !st.allow_offer_from(from) {
                        tracing::warn!(%from, seq = meta.seq, "rate-limiting ClipboardOffer from peer");
                        return;
                    }
                    if !st.is_valid_wire_seq(meta.seq) {
                        tracing::warn!(
                            %from,
                            seq = meta.seq,
                            local_seq = st.seq_anchor(),
                            "ignoring ClipboardOffer with excessive seq jump"
                        );
                        return;
                    }
                    st.lamport_seq = st.lamport_seq.max(meta.seq);
                    let replace = st
                        .latest_offer
                        .as_ref()
                        .is_none_or(|cur| clipboard_meta_precedes(&meta, cur));
                    if replace {
                        st.retire_files(&self.transfers, "Clipboard offer superseded");
                        // Peer `from` now owns a newer clipboard item, so any previously delivered
                        // content on `from` has been replaced.
                        st.peer_delivered.remove(&from);
                        let cancelled = st.cancel_all_outbound();
                        let rt = st.bulk.as_ref().map(|b| b.runtime_handle().clone());
                        st.latest_offer = Some(meta);
                        st.local_content = None;
                        self.has_pending_local_offer.store(false, Ordering::Release);
                        (cancelled, rt)
                    } else {
                        (Vec::new(), None)
                    }
                };
                if !cancelled_ui.is_empty() {
                    for ui_id in cancelled_ui {
                        self.transfers
                            .finish_with_state(&ui_id, TransferState::Cancelled);
                    }
                    if let Some(rt) = bulk_rt {
                        schedule_transfer_expiry(Arc::clone(&self.transfers), rt);
                    }
                }
            }
            _ => {}
        }
    }

    /// Called whenever Space-wide focus moves to `new_focus_host` (via `FocusGrant` or `Focus`).
    ///
    /// If the local host is the origin of the latest clipboard offer, `clipboardSync` is on,
    /// `new_focus_host` has not already received this exact `ContentId`, no transfer for this
    /// `ContentId` is already in flight to `new_focus_host`, and retries are not exhausted or in
    /// backoff, pushes the clipboard content over the separate bulk TCP connection.
    pub fn on_active_host_changed(self: &Arc<Self>, new_focus_host: HostId) {
        let local = new_focus_host == self.local_id;
        self.locally_focused.store(local, Ordering::Release);
        self.drags.focus_moved(self.local_id, new_focus_host);
        if local {
            self.prefetch_if_focused();
        } else {
            self.push_to(new_focus_host, None);
        }
    }

    fn push_to(self: &Arc<Self>, new_focus_host: HostId, request: Option<(u64, u64)>) {
        if !self.has_pending_local_offer.load(Ordering::Acquire) {
            return;
        }

        let (push_job, cancelled_ui) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled || new_focus_host == st.local_id {
                return;
            }
            let (offer_seq, offer_origin) = match st.latest_offer {
                Some(ref o) => (o.seq, o.origin),
                None => return,
            };
            if offer_origin != st.local_id {
                return;
            }
            let content_id = match st.local_content {
                Some((seq, cid, _)) if seq == offer_seq => cid,
                _ => return,
            };
            let files = st.local_files.clone();
            if let Some((seq, tid)) = request {
                if seq != offer_seq || !files.as_ref().is_some_and(|f| f.transfer_id == tid) {
                    return;
                }
            }
            let transfer_id = if let Some(files) = &files {
                if request.is_none()
                    && st.latest_offer.as_ref().unwrap().total_bytes > PREFETCH_BYTES
                {
                    return;
                }
                if st.peers.contains(&new_focus_host) {
                    if st.waiting.get(&new_focus_host) == Some(&files.transfer_id) {
                        // Both prefetch and paste pull only after the receiver installed its offer.
                        if request.is_none() {
                            return;
                        }
                        files.transfer_id
                    } else if request.is_none()
                        && st.peer_failures.contains_key(&(new_focus_host, content_id))
                    {
                        // Small prefetch may retry at a later focus grant under the existing
                        // backoff. The failed promise stays terminal; publish ordinary paths.
                        self.next_transfer_id.fetch_add(1, Ordering::Relaxed)
                    } else {
                        return;
                    }
                } else {
                    self.next_transfer_id.fetch_add(1, Ordering::Relaxed)
                }
            } else {
                self.next_transfer_id.fetch_add(1, Ordering::Relaxed)
            };
            let ui_id = outbound_ui(new_focus_host, transfer_id);
            // 1. Strict per-peer content-ID deduplication: never re-send already delivered content.
            if st.peer_delivered.get(&new_focus_host) == Some(&content_id) {
                return;
            }
            // 2. Bounded retry & backoff enforcement: never retry failed transfers forever.
            let now = Instant::now();
            if let Some(fail) = st.peer_failures.get(&(new_focus_host, content_id)) {
                if fail.attempts >= st.max_push_attempts {
                    tracing::debug!(
                        peer = %new_focus_host,
                        attempts = fail.attempts,
                        "skipping clipboard push: retry limit reached for content"
                    );
                    return;
                }
                if now < fail.next_retry_at {
                    tracing::debug!(
                        peer = %new_focus_host,
                        attempts = fail.attempts,
                        "skipping clipboard push: retry backoff active"
                    );
                    return;
                }
            }
            // 3. In-flight deduplication & concurrency cap (1 active outbound transfer per peer):
            //    reuse/join if identical content is already in flight; cancel older content.
            let mut cancelled_prev_ui: Option<String> = None;
            if let Some(active) = st.active_outbound.get(&new_focus_host) {
                if active.content_id == content_id {
                    tracing::debug!(
                        peer = %new_focus_host,
                        existing_transfer_id = active.transfer_id,
                        "reusing in-flight clipboard transfer for identical content"
                    );
                    return;
                }
                if let Some(old) = st.active_outbound.remove(&new_focus_host) {
                    old.cancel.stop();
                    cancelled_prev_ui = old.ui_id;
                }
            }
            let Some(bulk) = st.bulk.as_ref().map(Arc::clone) else {
                return;
            };
            let Some(offer) = st.latest_offer.clone() else {
                return;
            };
            let Some((_, _, content)) = st.local_content.clone() else {
                return;
            };
            let mark = st.local_mark;
            let track_in_ui = match &*content {
                ClipboardContent::Files { .. } => true,
                ClipboardContent::Image { png } => png.len() as u64 >= TRACKED_INLINE_IMAGE_MIN_BYTES,
                ClipboardContent::Text { .. } => false,
            };
            st.waiting.remove(&new_focus_host);
            if track_in_ui {
                self.transfers.insert(
                    ui_id.clone(),
                    offer.summary_name.clone(),
                    offer.total_bytes,
                    new_focus_host,
                    TransferDirection::Out,
                    TransferState::Queued,
                );
            }
            let cancel = TransferCancel::default();
            st.active_outbound.insert(
                new_focus_host,
                ActiveOutbound {
                    transfer_id,
                    ui_id: track_in_ui.then(|| ui_id.clone()),
                    content_id,
                    cancel: cancel.clone(),
                },
            );
            (
                (
                    bulk,
                    offer,
                    content_id,
                    content,
                    mark,
                    files,
                    transfer_id,
                    ui_id,
                    track_in_ui,
                    cancel,
                ),
                cancelled_prev_ui,
            )
        };

        let (bulk, mut offer, content_id, content, mark, files, transfer_id, ui_id, track_in_ui, cancel) =
            push_job;
        // The mark travels as the name of the transfer.
        if let Some(name) = CopyMark::transfer_name(&content, mark) {
            offer.summary_name = name.to_string();
        }
        let transfers = Arc::clone(&self.transfers);
        let state = Arc::clone(&self.state);
        let rt_handle = bulk.runtime_handle().clone();

        if let Some(prev_ui) = cancelled_ui {
            transfers.finish_with_state(&prev_ui, TransferState::Cancelled);
            schedule_transfer_expiry(Arc::clone(&transfers), rt_handle.clone());
        }

        rt_handle.spawn(async move {
            let content = Arc::unwrap_or_clone(content);
            let outcome = match cancel
                .run(execute_outbound_push(
                    Arc::clone(&bulk),
                    new_focus_host,
                    transfer_id,
                    offer,
                    content,
                    files,
                    track_in_ui.then(|| (Arc::clone(&transfers), ui_id.clone())),
                ))
                .await
            {
                None => PushOutcome::Cancelled,
                Some(Ok(())) => PushOutcome::Ok,
                Some(Err(err)) => PushOutcome::Failed(err),
            };

            let terminal_state = {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                if st
                    .active_outbound
                    .get(&new_focus_host)
                    .is_some_and(|a| a.transfer_id == transfer_id)
                {
                    st.active_outbound.remove(&new_focus_host);
                }
                match if cancel.is_cancelled() { PushOutcome::Cancelled } else { outcome } {
                    PushOutcome::Ok => {
                        // A private mark that was found after this transfer began has not
                        // reached the peer: the content goes there again, with it.
                        let marked_since = mark != CopyMark::Private
                            && st.local_mark == CopyMark::Private
                            && st.local_content.as_ref().is_some_and(|(_, cid, _)| *cid == content_id);
                        if !marked_since {
                            st.peer_delivered.insert(new_focus_host, content_id);
                        }
                        st.peer_failures.remove(&(new_focus_host, content_id));
                        TransferState::Done
                    }
                    PushOutcome::Cancelled => {
                        tracing::debug!(
                            peer = %new_focus_host,
                            transfer_id,
                            "clipboard bulk push cancelled"
                        );
                        TransferState::Cancelled
                    }
                    PushOutcome::Failed(ref err) => {
                        tracing::warn!(
                            peer = %new_focus_host,
                            transfer_id,
                            error = %err,
                            "clipboard bulk push failed"
                        );
                        let max_attempts = st.max_push_attempts;
                        let base_backoff = st.initial_retry_backoff;
                        let permanent = is_permanent_push_rejection(err);
                        let entry = st
                            .peer_failures
                            .entry((new_focus_host, content_id))
                            .or_insert(FailureRecord {
                                attempts: 0,
                                next_retry_at: Instant::now(),
                            });
                        if permanent {
                            entry.attempts = max_attempts;
                            entry.next_retry_at = Instant::now();
                        } else {
                            entry.attempts = entry.attempts.saturating_add(1);
                            let shift = entry.attempts.saturating_sub(1).min(6);
                            let delay = base_backoff
                                .checked_mul(1u32 << shift)
                                .unwrap_or(Duration::from_secs(60));
                            entry.next_retry_at = Instant::now() + delay;
                        }
                        TransferState::Failed
                    }
                }
            };

            if terminal_state == TransferState::Failed && track_in_ui {
                let st = state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(send) = &st.send_peer {
                    send(
                        new_focus_host,
                        Message::ClipboardFileUnavailable {
                            origin: st.local_id,
                            transfer_id,
                        },
                    );
                }
            }
            if track_in_ui {
                transfers.finish_with_state(&ui_id, terminal_state);
                schedule_transfer_expiry(transfers, bulk.runtime_handle().clone());
            }
        });
    }

    /// Stop selected jobs under the state lock, then notify each peer outside the lock.
    pub fn cancel_transfer(&self, id: Option<&str>) {
        self.drags.cancel_ui(id);
        let jobs = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut jobs = Vec::new();
            let local_id = st.local_id;
            st.waiting.retain(|&peer, tid| {
                let ui = outbound_ui(peer, *tid);
                if id.is_none_or(|id| id == ui) {
                    jobs.push((peer, local_id, *tid, ui));
                    false
                } else {
                    true
                }
            });
            if let Some(f) = &st.remote_files {
                let ui = DaemonBulkHandler::inbound_ui_id(f.from, f.transfer_id);
                if id.is_none_or(|id| id == ui) && !f.promise.completed()
                    && !st.active_inbound.contains_key(&f.from) {
                    f.promise.fail("Clipboard transfer cancelled");
                    let (from, tid) = (f.from, f.transfer_id);
                    st.cancelled_inbound.insert(from, tid);
                    jobs.push((from, from, tid, ui));
                }
            }
            for (&peer, a) in &st.active_outbound {
                if let Some(ui) = a.ui_id.as_ref().filter(|ui| id.is_none_or(|id| id == *ui)) {
                    a.cancel.request();
                    jobs.push((peer, st.local_id, a.transfer_id, ui.clone()));
                }
            }
            for (peer, _, _, _) in &jobs {
                st.suppress_outbound(*peer);
            }
            for (&peer, a) in &st.active_inbound {
                if let Some(ui) = a.ui_id.as_ref().filter(|ui| id.is_none_or(|id| id == *ui)) {
                    if let Some(f) = st
                        .remote_files
                        .as_ref()
                        .filter(|f| f.from == peer && f.transfer_id == a.transfer_id)
                    {
                        f.promise.fail("Clipboard transfer cancelled");
                    }
                    a.cancel.request();
                    jobs.push((peer, peer, a.transfer_id, ui.clone()));
                }
            }
            jobs
        };
        for (peer, origin, transfer_id, ui) in jobs {
            self.transfers
                .finish_with_state(&ui, TransferState::Cancelled);
            self.send_cancel(peer, origin, transfer_id, false);
        }
    }

    fn send_cancel(&self, peer: HostId, origin: HostId, transfer_id: u64, ack: bool) {
        let (send, runtime) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let (Some(send), Some(bulk)) = (&st.send_peer, &st.bulk) else { return };
            (Arc::clone(send), bulk.runtime_handle().clone())
        };
        let msg = Message::ClipboardCancel { origin, transfer_id, ack };
        if !send(peer, msg.clone()) {
            // The control writer is bounded. Retry off the UI thread within the socket grace time.
            runtime.spawn(async move {
                for _ in 0..8 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    if send(peer, msg.clone()) { return; }
                }
                tracing::debug!(%peer, transfer_id, "clipboard cancel control unavailable");
            });
        }
    }

    /// Snapshot of active and recently-finished transfers for [`crate::Snapshot::transfers`].
    pub fn transfers_snapshot(&self) -> Vec<TransferSnapshot> {
        self.transfers.snapshot()
    }

    /// Actual bound local TCP address of the bulk listener, if a Space is active.
    pub fn bulk_local_addr(&self) -> Option<SocketAddr> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bulk
            .as_ref()
            .map(|b| b.local_addr())
    }

    /// Stop the OS clipboard watcher and shut down the bulk listener.
    pub fn shutdown(&self) {
        self.on_space_stopped();
        self.backend.stop_watch();
    }

    fn on_local_clipboard_changed(&self) {
        let (enabled, in_space, max_file_bytes) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.enabled, st.bulk.is_some(), st.max_file_bytes())
        };
        let ticket = self.history.ticket();
        if !in_space || (!enabled && ticket.is_none()) {
            return;
        }

        let (content, private) = match self.backend.read_marked() {
            Ok(Some(read)) => (Arc::new(read.content), read.private),
            Ok(None) => {
                self.history.saw_something_else();
                if !enabled {
                    return;
                }
                self.withdraw_local_files();
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .rejected_file_paths = None;
                return;
            }
            Err(err) => {
                tracing::debug!(error = %err, "failed to read local clipboard on change");
                return;
            }
        };

        if let (Some(ticket), true) = (ticket, private) {
            self.history.refuse(ticket, &content);
        }
        if !enabled {
            // Only the history wants this copy; the state of the sync stays as it is.
            if let (Some(ticket), false) = (ticket, private || self.is_received_content(&content)) {
                self.history.record(ticket, &content, HistorySource::ThisComputer);
            }
            return;
        }

        let files = if let ClipboardContent::Files { paths } = &*content {
            self.history.saw_something_else();
            match LocalFiles::snapshot(paths, max_file_bytes) {
                Ok(files) => Some(files),
                Err(reason) => {
                    // `reason` can contain file paths. Only the classified message is logged
                    // and shown.
                    let message = file_offer_error_message(&reason, max_file_bytes);
                    tracing::debug!(%message, "skipping clipboard file offer");
                    self.withdraw_local_files();
                    // The OS can report one copy several times: tell the user once per copy.
                    let first = {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        let first = st.rejected_file_paths.as_ref() != Some(paths);
                        st.rejected_file_paths = Some(paths.clone());
                        first
                    };
                    if first {
                        self.transfers.report_error(message);
                    }
                    return;
                }
            }
        } else {
            None
        };
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rejected_file_paths = None;
        let mark = if private { CopyMark::Private } else { self.history.known_mark(&content) };
        let echo = self.publish_local(Arc::clone(&content), files, mark, false);
        if let (Some(ticket), false) = (ticket, private || echo) {
            self.history.record(ticket, &content, HistorySource::ThisComputer);
        }
    }

    /// Whether the clipboard still holds what Seam itself received and wrote.
    fn is_received_content(&self, content: &ClipboardContent) -> bool {
        summarize_and_fingerprint(content, None).is_some_and(|(.., content_id)| {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.suppressed_content_ids.contains(&content_id)
        })
    }

    /// Offer what this computer's clipboard holds now to the other computers. `put_back`: it was
    /// put there from the history, so a peer may have had it before and lost it since. Returns
    /// `true` when the content is an echo of what Seam received and wrote.
    fn publish_local(
        &self,
        content: Arc<ClipboardContent>,
        mut files: Option<LocalFiles>,
        mark: CopyMark,
        put_back: bool,
    ) -> bool {
        let Some((kind, summary_name, total_bytes, file_count, content_id)) =
            summarize_and_fingerprint(&content, files.as_ref())
        else {
            self.withdraw_local_files();
            return false;
        };

        let (meta, broadcast_fn, cancelled_ui, bulk_rt) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled || st.bulk.is_none() {
                return false;
            }
            // Anti-echo guard 1: suppress any notification whose content fingerprint matches what
            // Seam itself just received and wrote to the OS clipboard.
            if !put_back && st.suppressed_content_ids.contains(&content_id) {
                tracing::debug!(
                    summary = %summary_name,
                    "suppressing local clipboard echo matching last received content"
                );
                return true;
            }
            // Anti-echo guard 2: suppress duplicate notifications when local clipboard content has
            // not actually changed (e.g. OS clipboard history or pasteboard metadata bumps).
            if st.last_local_content_id == Some(content_id)
                && st
                    .latest_offer
                    .as_ref()
                    .is_some_and(|o| o.origin == st.local_id)
            {
                tracing::debug!(
                    summary = %summary_name,
                    "suppressing duplicate local clipboard change with unchanged content id"
                );
                // Copied again from a password manager: what is still to be sent is private, and
                // a computer that has it without the mark gets it again, with the mark.
                if mark > st.local_mark {
                    st.local_mark = mark;
                    if mark == CopyMark::Private {
                        st.peer_delivered.retain(|_, delivered| *delivered != content_id);
                    }
                }
                if put_back {
                    st.peer_delivered.clear();
                }
                return false;
            }

            // Genuinely new local copy: clear remote suppression, cancel obsolete outbound
            // transfers, prune stale failure entries, and announce new offer.
            st.retire_files(&self.transfers, "Clipboard offer superseded");
            st.suppressed_content_ids.clear();
            if files.is_some() || put_back {
                // An intervening unpasted offer can replace a previously delivered clipboard.
                // This is a genuinely new copy. Duplicate notifications returned above.
                st.peer_delivered.clear();
            }
            st.last_local_content_id = Some(content_id);
            st.peer_failures.retain(|(_, cid), _| *cid == content_id);

            let mut cancelled = Vec::new();
            let superseded_peers: Vec<HostId> = st
                .active_outbound
                .iter()
                .filter(|(_, a)| a.content_id != content_id)
                .map(|(p, _)| *p)
                .collect();
            for p in superseded_peers {
                if let Some(old) = st.active_outbound.remove(&p) {
                    old.cancel.stop();
                    if let Some(ui_id) = old.ui_id {
                        cancelled.push(ui_id);
                    }
                }
            }

            let seq = st.next_seq();
            let meta = ClipboardMeta {
                seq,
                origin: st.local_id,
                kind,
                summary_name,
                total_bytes,
                file_count,
            };
            st.latest_offer = Some(meta.clone());
            if let Some(files) = &mut files {
                files.transfer_id = self.next_transfer_id.fetch_add(1, Ordering::Relaxed);
                st.local_files = Some(files.clone());
            }
            st.local_content = Some((seq, content_id, content));
            st.local_mark = mark;
            st.last_applied_seq = st.last_applied_seq.max(seq);
            self.has_pending_local_offer.store(true, Ordering::Release);
            let rt = st.bulk.as_ref().map(|b| b.runtime_handle().clone());
            (meta, st.broadcast.clone(), cancelled, rt)
        };

        if !cancelled_ui.is_empty() {
            for ui_id in cancelled_ui {
                self.transfers
                    .finish_with_state(&ui_id, TransferState::Cancelled);
            }
            if let Some(rt) = bulk_rt {
                schedule_transfer_expiry(Arc::clone(&self.transfers), rt);
            }
        }

        if let Some(files) = files {
            let (send, peers) = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                (st.send_peer.clone(), st.peers.clone())
            };
            if let Some(send) = send {
                for peer in peers {
                    self.announce_files(peer, &files, &meta, &send);
                }
            }
        } else if let Some(broadcast) = broadcast_fn {
            broadcast(&Message::ClipboardOffer(meta));
        }
        false
    }
}

enum PushOutcome {
    Ok,
    Cancelled,
    Failed(seam_net::NetError),
}

fn is_permanent_push_rejection(err: &seam_net::NetError) -> bool {
    let seam_net::NetError::PeerRejected(reason) = err else {
        return false;
    };
    let lower = reason.to_ascii_lowercase();
    lower.contains("disabled")
        || lower.contains("exceeds receiver")
        || lower.contains("transfer size")
        || lower.contains("too many")
        || lower.contains("unsafe transfer path")
        || lower.contains("conflicts with regular file")
        || lower.contains("case-colliding")
}

async fn execute_outbound_push(
    bulk: Arc<BulkNode>,
    peer_id: HostId,
    transfer_id: u64,
    offer: ClipboardMeta,
    content: ClipboardContent,
    files: Option<LocalFiles>,
    progress_ui: Option<(Arc<TransferTracker>, String)>,
) -> Result<(), seam_net::NetError> {
    if let Some((ref tracker, ref ui_id)) = progress_ui {
        tracker.mark_active(ui_id);
    }

    let progress_cb = progress_ui.as_ref().map(|(tracker, ui_id)| {
        let t = Arc::clone(tracker);
        let id = ui_id.clone();
        Box::new(move |bytes: u64, total: u64| {
            t.update_progress(&id, bytes, total);
        }) as seam_net::bulk::OutboundProgressFn
    });

    match content {
        ClipboardContent::Text { plain, html } => {
            bulk.send_inline_text(
                peer_id,
                transfer_id,
                offer.seq,
                offer.summary_name,
                plain.into_bytes(),
                html.map(String::into_bytes),
                progress_cb,
            )
            .await
        }
        ClipboardContent::Image { png } => {
            bulk.send_inline_image(
                peer_id,
                transfer_id,
                offer.seq,
                offer.summary_name,
                png,
                progress_cb,
            )
            .await
        }
        ClipboardContent::Files { paths } => {
            if !bulk.has_peer(peer_id) {
                return Err(seam_net::NetError::NotConnected(peer_id));
            }
            let files = files
                .ok_or_else(|| seam_net::NetError::PeerRejected("file offer expired".into()))?;
            let specs = tokio::task::spawn_blocking(move || {
                let current = LocalFiles::snapshot(&paths, offer.total_bytes)?;
                if current.id != files.id {
                    return Err("clipboard source changed since copy".to_string());
                }
                Ok(Arc::unwrap_or_clone(files.specs))
            })
            .await
            .map_err(|e| seam_net::NetError::Io(std::io::Error::other(e)))?
            .map_err(seam_net::NetError::PeerRejected)?;

            bulk.send_files(
                peer_id,
                transfer_id,
                offer.seq,
                offer.summary_name,
                specs,
                progress_cb,
            )
            .await
        }
    }
}

fn schedule_transfer_expiry(transfers: Arc<TransferTracker>, rt: tokio::runtime::Handle) {
    rt.spawn(async move {
        tokio::time::sleep(FINISHED_TRANSFER_RETENTION + Duration::from_millis(50)).await;
        transfers.prune_expired();
    });
}

fn content_id_text(plain: &str, html: Option<&str>) -> ContentId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"seam-content-id-v1:text");
    hasher.update(&(plain.len() as u64).to_le_bytes());
    hasher.update(plain.as_bytes());
    match html {
        Some(h) => {
            hasher.update(&[1]);
            hasher.update(&(h.len() as u64).to_le_bytes());
            hasher.update(h.as_bytes());
        }
        None => {
            hasher.update(&[0]);
        }
    }
    *hasher.finalize().as_bytes()
}

fn content_id_image(png: &[u8]) -> ContentId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"seam-content-id-v1:image");
    hasher.update(&(png.len() as u64).to_le_bytes());
    hasher.update(png);
    *hasher.finalize().as_bytes()
}

/// Order-independent identity of names, sizes and source metadata stamps in a selection.
fn content_id_files(entries: &[(String, bool, u64, [u8; 32])]) -> ContentId {
    let mut sorted: Vec<(&str, bool, u64, &[u8; 32])> = entries
        .iter()
        .map(|(p, d, s, h)| (p.as_str(), *d, *s, h))
        .collect();
    sorted.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"seam-content-id-v2:file-metadata");
    hasher.update(&(sorted.len() as u64).to_le_bytes());
    for (rel_path, is_dir, size, stamp) in sorted {
        hasher.update(&(rel_path.len() as u64).to_le_bytes());
        hasher.update(rel_path.as_bytes());
        hasher.update(&[u8::from(is_dir)]);
        hasher.update(&size.to_le_bytes());
        hasher.update(stamp);
    }
    *hasher.finalize().as_bytes()
}

fn summarize_and_fingerprint(
    content: &ClipboardContent,
    files: Option<&LocalFiles>,
) -> Option<(ClipboardKind, String, u64, u32, ContentId)> {
    match content {
        ClipboardContent::Text { plain, html } => {
            let total = plain.len() + html.as_ref().map_or(0, String::len);
            if total == 0 || total > MAX_INLINE_CLIPBOARD_BYTES {
                return None;
            }
            let cid = content_id_text(plain, html.as_deref());
            Some((ClipboardKind::Text, "Text".to_string(), total as u64, 1, cid))
        }
        ClipboardContent::Image { png } => {
            if png.is_empty() || png.len() > MAX_INLINE_CLIPBOARD_BYTES {
                return None;
            }
            let cid = content_id_image(png);
            Some((
                ClipboardKind::Image,
                "Image.png".to_string(),
                png.len() as u64,
                1,
                cid,
            ))
        }
        ClipboardContent::Files { paths } => {
            if paths.is_empty() {
                return None;
            }
            let files = files?;
            let cid = files.id;
            let total_bytes = files.entries.iter().map(|s| s.size).sum();
            let file_count = files.entries.iter().filter(|s| !s.is_dir).count() as u32;
            let summary_name = if paths.len() == 1 {
                paths[0]
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "File".to_string())
            } else {
                format!("{} items", paths.len())
            };
            Some((
                ClipboardKind::Files,
                summary_name,
                total_bytes,
                file_count,
                cid,
            ))
        }
    }
}

/// Turn a [`collect_outbound_files`] failure into a short message for the user. The raw reason
/// may name files, so it is never shown or logged.
fn file_offer_error_message(reason: &str, max_file_bytes: u64) -> String {
    if reason.contains("exceeds max") || reason.contains("size overflow") {
        let mb = max_file_bytes / (1024 * 1024);
        let limit = if mb >= 1024 && mb.is_multiple_of(1024) {
            format!("{} GB", mb / 1024)
        } else {
            format!("{mb} MB")
        };
        format!("Copied files are larger than Max file size ({limit})")
    } else if reason.contains("file count exceeds") {
        format!("Too many files copied to share (limit {MAX_BULK_FILES_PER_TRANSFER})")
    } else if reason.contains("no regular files") {
        "Nothing in the copied files can be shared".to_string()
    } else {
        "Copied files can't be read, so they are not shared".to_string()
    }
}

/// Walk `paths` (regular files and directories, ignoring symlinks) into relative [`OutboundFileSpec`]
/// entries while enforcing `max_file_bytes` and [`MAX_BULK_FILES_PER_TRANSFER`].
pub fn collect_outbound_files(
    paths: &[PathBuf],
    max_file_bytes: u64,
) -> Result<Vec<OutboundFileSpec>, String> {
    let mut specs = Vec::new();
    let mut total_bytes = 0u64;
    let mut used_roots = HashSet::new();

    for path in paths {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            tracing::debug!("skipping symlink in clipboard files");
            continue;
        }
        let raw_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        let mut root_name = sanitize_entry_name(&raw_name);
        if !used_roots.insert(root_name.clone()) {
            let mut n = 1u32;
            loop {
                let candidate = format!("{root_name} ({n})");
                if used_roots.insert(candidate.clone()) {
                    root_name = candidate;
                    break;
                }
                n += 1;
            }
        }

        if meta.is_file() {
            if specs.len() >= MAX_BULK_FILES_PER_TRANSFER {
                return Err("file count exceeds transfer limit".to_string());
            }
            let size = meta.len();
            total_bytes = total_bytes
                .checked_add(size)
                .ok_or_else(|| "transfer size overflow".to_string())?;
            if total_bytes > max_file_bytes {
                return Err(format!(
                    "files total {} bytes exceeds max {} bytes",
                    total_bytes, max_file_bytes
                ));
            }
            specs.push(OutboundFileSpec {
                rel_path: root_name,
                is_dir: false,
                size,
                source: Some(OutboundFileSource::Disk(path.clone())),
            });
        } else if meta.is_dir() {
            walk_dir_recursive(
                path,
                &root_name,
                max_file_bytes,
                &mut total_bytes,
                &mut specs,
            )?;
        }
    }

    if specs.is_empty() {
        return Err("no regular files or directories to transfer".to_string());
    }
    Ok(specs)
}

fn walk_dir_recursive(
    disk_dir: &Path,
    rel_prefix: &str,
    max_file_bytes: u64,
    total_bytes: &mut u64,
    specs: &mut Vec<OutboundFileSpec>,
) -> Result<(), String> {
    if specs.len() >= MAX_BULK_FILES_PER_TRANSFER {
        return Err("file count exceeds transfer limit".to_string());
    }
    specs.push(OutboundFileSpec {
        rel_path: rel_prefix.to_string(),
        is_dir: true,
        size: 0,
        source: Some(OutboundFileSource::Disk(disk_dir.to_owned())),
    });

    let read_dir = fs::read_dir(disk_dir)
        .map_err(|e| format!("cannot read dir {}: {e}", disk_dir.display()))?;
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|e| format!("read_dir error: {e}"))?;
        children.push(entry.path());
    }
    children.sort();

    for child in children {
        let meta = fs::symlink_metadata(&child)
            .map_err(|e| format!("cannot stat {}: {e}", child.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let child_name = child
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "item".to_string());
        let safe_child = sanitize_entry_name(&child_name);
        let rel = format!("{rel_prefix}/{safe_child}");

        if meta.is_file() {
            if specs.len() >= MAX_BULK_FILES_PER_TRANSFER {
                return Err("file count exceeds transfer limit".to_string());
            }
            let size = meta.len();
            *total_bytes = total_bytes
                .checked_add(size)
                .ok_or_else(|| "transfer size overflow".to_string())?;
            if *total_bytes > max_file_bytes {
                return Err(format!(
                    "files total {} bytes exceeds max {} bytes",
                    *total_bytes, max_file_bytes
                ));
            }
            specs.push(OutboundFileSpec {
                rel_path: rel,
                is_dir: false,
                size,
                source: Some(OutboundFileSource::Disk(child)),
            });
        } else if meta.is_dir() {
            walk_dir_recursive(&child, &rel, max_file_bytes, total_bytes, specs)?;
        }
    }
    Ok(())
}

struct InboundBytesGuard {
    counter: Arc<AtomicU64>,
    reserved: u64,
}

impl InboundBytesGuard {
    fn try_reserve(counter: &Arc<AtomicU64>, bytes: u64, limit: u64) -> Result<Self, String> {
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            let next = cur
                .checked_add(bytes)
                .ok_or_else(|| "concurrent inbound transfer byte budget overflow".to_string())?;
            if next > limit {
                return Err(format!(
                    "concurrent inbound file transfers ({next} bytes) exceed receiver limit ({limit} bytes)"
                ));
            }
            match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Ok(Self {
                        counter: Arc::clone(counter),
                        reserved: bytes,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for InboundBytesGuard {
    fn drop(&mut self) {
        if self.reserved > 0 {
            self.counter.fetch_sub(self.reserved, Ordering::AcqRel);
            self.reserved = 0;
        }
    }
}

struct DaemonBulkHandler {
    backend: Arc<dyn ClipboardBackend>,
    state: Arc<Mutex<ClipboardState>>,
    transfers: Arc<TransferTracker>,
    active_inbound_bytes: Arc<AtomicU64>,
    has_pending_local_offer: Arc<AtomicBool>,
    history: Arc<HistoryKeeper>,
    write_order: Arc<Mutex<()>>,
}

impl DaemonBulkHandler {
    fn inbound_ui_id(from: HostId, transfer_id: u64) -> String {
        format!("in-{from}-{transfer_id}")
    }

    /// The drag table, while dragging files is on. Off, a transfer whose number has the
    /// drag bit is treated like any other, as before.
    fn drags_if_on(&self) -> Option<Arc<FileDrags>> {
        let drags = Arc::clone(&self.state.lock().unwrap_or_else(|e| e.into_inner()).drags);
        drags.is_on().then_some(drags)
    }

    fn apply_clipboard_if_current(
        &self,
        from: HostId,
        seq: u64,
        content_id: ContentId,
        content: ClipboardContent,
        mark: ReceivedMark,
    ) {
        if seq == 0 || seq >= MAX_WIRE_SEQ {
            return;
        }
        let ticket = self.history.ticket();
        let _order = self.write_order.lock().unwrap_or_else(|e| e.into_inner());
        let should_apply = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled
                || !st.is_valid_wire_seq(seq)
                || st.latest_offer.as_ref().is_some_and(|m| (m.seq,m.origin) > (seq,from))
            {
                false
            } else if seq >= st.last_applied_seq {
                st.last_applied_seq = seq;
                st.lamport_seq = st.lamport_seq.max(seq);
                // Record suppressed content ID BEFORE calling `backend.write()` so even a
                // synchronous OS echo callback inside `write()` is immediately suppressed!
                st.suppressed_content_ids.clear();
                st.suppressed_content_ids.insert(content_id);
                st.peer_delivered.insert(from, content_id);
                st.local_content = None;
                self.has_pending_local_offer.store(false, Ordering::Release);
                true
            } else {
                false
            }
        };
        let private = mark.said == CopyMark::Private;
        if should_apply {
            self.history.before_remote_write(mark, &content);
            // What was copied with a private mark is written with this system's private marks,
            // so its own history and clipboard managers leave it out as the sender's did.
            if let Err(err) = self.backend.write_marked(&content, private) {
                tracing::warn!(error = %err, "failed to write received clipboard content to OS");
            } else if let (Some(ticket), true) = (ticket, mark.listable) {
                let source = HistorySource::Computer(from.to_string());
                self.history.record(ticket, &Arc::new(content), source);
            }
        } else if private {
            self.history.refuse_received(&content);
        }
    }
}

impl BulkHandler for DaemonBulkHandler {
    fn inbound_cancel(&self, from: HostId, header: &BulkTransferHeader) -> Option<TransferCancel> {
        if is_drag_transfer(header.transfer_id) {
            if let Some(drags) = self.drags_if_on() {
                return Some(drags.inbound_cancel(from, header.transfer_id));
            }
        }
        if !matches!(header.payload, BulkPayloadHeader::Files { .. })
            && !(matches!(header.payload, BulkPayloadHeader::InlineImage { .. })
                && header.total_bytes >= TRACKED_INLINE_IMAGE_MIN_BYTES)
        {
            return None;
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = st
            .active_inbound
            .get(&from)
            .filter(|a| a.transfer_id == header.transfer_id)
        {
            return Some(active.cancel.clone());
        }
        // Another accept or disconnect already superseded this just-accepted stream.
        let cancel = TransferCancel::default();
        cancel.stop();
        Some(cancel)
    }

    fn max_file_bytes(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .max_file_bytes()
    }

    fn accept_transfer(
        &self,
        from: HostId,
        header: &BulkTransferHeader,
    ) -> Result<Option<Box<dyn BulkFileReceiver>>, String> {
        // A drag's transfer is decided by the drag table alone, before any rule of the
        // clipboard: no sequence number, offer or running paste has a say in it.
        if is_drag_transfer(header.transfer_id) {
            if let Some(drags) = self.drags_if_on() {
                return drags.accept(from, header);
            }
        }
        if header.seq == 0 || header.seq >= MAX_WIRE_SEQ {
            return Err(format!("transfer seq {} out of allowed range", header.seq));
        }
        let (enabled, seq_ok, downloads_dir, max_file_bytes, rt_handle) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.enabled,
                st.is_valid_wire_seq(header.seq),
                st.downloads_dir.clone(),
                st.max_file_bytes(),
                st.bulk.as_ref().map(|b| b.runtime_handle().clone()),
            )
        };
        if !seq_ok {
            return Err(format!("transfer seq {} jumps too far ahead", header.seq));
        }
        if !enabled {
            return Err("clipboard sync disabled on receiver".to_string());
        }

        let ui_id = Self::inbound_ui_id(from, header.transfer_id);
        let mark = CopyMark::of_transfer(&header.summary_name);
        let safe_summary = if matches!(header.payload, BulkPayloadHeader::Files { .. }) {
            sanitize_name(&header.summary_name, MAX_SUMMARY_NAME_LEN, "Clipboard")
        } else {
            self.history.announce(from, header.transfer_id, mark);
            sanitize_name(CopyMark::display_name(&header.summary_name), MAX_SUMMARY_NAME_LEN, "Clipboard")
        };

        match &header.payload {
            BulkPayloadHeader::InlineText { .. } => Ok(None),
            BulkPayloadHeader::InlineImage { .. } => {
                if header.total_bytes >= TRACKED_INLINE_IMAGE_MIN_BYTES {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st
                        .cancelled_inbound
                        .get(&from)
                        .is_some_and(|&id| header.transfer_id <= id)
                        || st
                            .active_inbound
                            .get(&from)
                            .is_some_and(|a| header.seq <= a.seq)
                    {
                        return Err("cancelled or superseded clipboard transfer".into());
                    }
                    if let Some(old) = st.active_inbound.insert(
                        from,
                        ActiveInbound {
                            transfer_id: header.transfer_id,
                            seq: header.seq,
                            ui_id: Some(ui_id.clone()),
                            cancel: TransferCancel::default(),
                        },
                    ) {
                        old.cancel.stop();
                        if let Some(ui) = old.ui_id {
                            self.transfers
                                .finish_with_state(&ui, TransferState::Cancelled);
                        }
                    }
                    self.transfers.insert(
                        ui_id,
                        safe_summary,
                        header.total_bytes,
                        from,
                        TransferDirection::In,
                        TransferState::Active,
                    );
                }
                Ok(None)
            }
            BulkPayloadHeader::Files {
                entries,
                total_bytes,
            } => {
                if *total_bytes > max_file_bytes {
                    return Err(format!(
                        "transfer size {} exceeds receiver max {} bytes",
                        total_bytes, max_file_bytes
                    ));
                }

                let promise = {
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(f) = st.remote_files.as_ref().filter(|f| {
                        (f.from, f.seq, f.transfer_id) == (from, header.seq, header.transfer_id)
                    }) else {
                        return Err(
                            "unsolicited bulk file transfer without matching clipboard offer"
                                .into(),
                        );
                    };
                    if f.total_bytes != *total_bytes
                        || header.total_bytes != *total_bytes
                        || f.promise.entries.len() != entries.len()
                        || !f.promise.entries.iter().zip(entries).all(|(a, b)| {
                            a.rel_path == b.rel_path && a.is_dir == b.is_dir && a.size == b.size
                        })
                    {
                        return Err("bulk manifest differs from clipboard offer".into());
                    }
                    if *total_bytes > PREFETCH_BYTES && !f.promise.requested() {
                        return Err("large clipboard transfer was not requested".into());
                    }
                    Some(Arc::clone(&f.promise))
                };

                // Validate & sanitize EVERY entry path before creating any directories or files.
                // Also reject case-insensitive duplicate paths and file/directory prefix conflicts
                // (e.g., regular file `a` colliding with `a/b`).
                let mut sanitized_paths = Vec::with_capacity(entries.len());
                let mut entry_is_dir = Vec::with_capacity(entries.len());
                let mut entry_sizes = Vec::with_capacity(entries.len());
                let mut top_level_order: Vec<String> = Vec::new();
                let mut top_level_seen: HashSet<String> = HashSet::new();
                let mut seen_lower: HashSet<String> = HashSet::with_capacity(entries.len());
                let mut file_keys: HashSet<String> = HashSet::new();
                let mut entry_keys: Vec<(String, bool)> = Vec::with_capacity(entries.len());

                for entry in entries {
                    let rel = validate_and_sanitize_rel_path(&entry.rel_path)
                        .map_err(|e| format!("unsafe transfer path '{}': {e}", entry.rel_path))?;
                    let norm_parts: Vec<String> = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
                        .collect();
                    let lower_key = norm_parts.join("/");
                    if !seen_lower.insert(lower_key.clone()) {
                        return Err(format!(
                            "duplicate or case-colliding path in transfer: '{}'",
                            entry.rel_path
                        ));
                    }
                    if !entry.is_dir {
                        file_keys.insert(lower_key.clone());
                    }
                    entry_keys.push((lower_key, entry.is_dir));

                    if let Some(first) = rel.components().next() {
                        let top = first.as_os_str().to_string_lossy().into_owned();
                        if top_level_seen.insert(top.to_lowercase()) {
                            top_level_order.push(top);
                        }
                    }
                    sanitized_paths.push(rel);
                    entry_is_dir.push(entry.is_dir);
                    entry_sizes.push(entry.size);
                }

                // Verify no entry uses a regular file path as an ancestor directory prefix.
                for (key, _) in &entry_keys {
                    let mut prefix_end = 0usize;
                    while let Some(rel_slash) = key[prefix_end..].find('/') {
                        let slash_pos = prefix_end + rel_slash;
                        let ancestor = &key[..slash_pos];
                        if file_keys.contains(ancestor) {
                            return Err(format!(
                                "transfer path '{key}' conflicts with regular file '{ancestor}'"
                            ));
                        }
                        prefix_end = slash_pos + 1;
                    }
                }

                // Cap active inbound file transfers per peer: reject duplicate/stale seq while a
                // transfer from the same peer is already active, before allocating budget/disk.
                {
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(existing) = st.active_inbound.get(&from) {
                        if header.seq <= existing.seq {
                            return Err(
                                "duplicate or superseded file transfer already in progress"
                                    .to_string(),
                            );
                        }
                    }
                }

                // Enforce global concurrent inbound file-bytes budget across all active transfers.
                let budget_guard = InboundBytesGuard::try_reserve(
                    &self.active_inbound_bytes,
                    *total_bytes,
                    max_file_bytes,
                )?;

                fs::create_dir_all(&downloads_dir)
                    .map_err(|e| format!("failed to create downloads dir: {e}"))?;

                let staging_dir = downloads_dir.join(format!(".seam-incoming-{}", Uuid::new_v4()));
                #[cfg(unix)]
                let created = {
                    use std::os::unix::fs::DirBuilderExt;
                    fs::DirBuilder::new().mode(0o700).create(&staging_dir)
                };
                #[cfg(not(unix))]
                let created = fs::create_dir(&staging_dir);
                created.map_err(|e| format!("failed to create staging dir: {e}"))?;

                let superseded_ui = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st
                        .cancelled_inbound
                        .get(&from)
                        .is_some_and(|&id| header.transfer_id <= id)
                    {
                        let _ = fs::remove_dir_all(&staging_dir);
                        return Err("cancelled clipboard transfer".into());
                    }
                    if promise.is_some()
                        && !st
                            .remote_files
                            .as_ref()
                            .is_some_and(|f| f.from == from && f.transfer_id == header.transfer_id)
                    {
                        let _ = fs::remove_dir_all(&staging_dir);
                        return Err("superseded file promise".into());
                    }
                    if let Some(existing) = st.active_inbound.get(&from) {
                        if header.seq <= existing.seq {
                            let _ = fs::remove_dir_all(&staging_dir);
                            return Err(
                                "duplicate or superseded file transfer already in progress"
                                    .to_string(),
                            );
                        }
                    }
                    let prev = st.active_inbound.insert(
                        from,
                        ActiveInbound {
                            cancel: TransferCancel::default(),
                            transfer_id: header.transfer_id,
                            seq: header.seq,
                            ui_id: Some(ui_id.clone()),
                        },
                    );
                    self.transfers.insert(
                        ui_id.clone(),
                        safe_summary,
                        header.total_bytes,
                        from,
                        TransferDirection::In,
                        TransferState::Active,
                    );
                    prev.and_then(|p| {
                        p.cancel.stop();
                        p.ui_id
                    })
                };

                if let Some(old_ui) = superseded_ui {
                    self.transfers
                        .finish_with_state(&old_ui, TransferState::Cancelled);
                }

                if let Some(p) = &promise {
                    p.receiving(&staging_dir);
                }
                let entry_hashes = vec![[0u8; 32]; sanitized_paths.len()];
                Ok(Some(Box::new(DiskBulkFileReceiver {
                    from,
                    transfer_id: header.transfer_id,
                    ui_id,
                    downloads_dir,
                    staging_dir,
                    sanitized_paths,
                    entry_is_dir,
                    entry_sizes,
                    entry_hashes,
                    top_level_order,
                    current_file: None,
                    current_index: 0,
                    promise,
                    seq: header.seq,
                    committed: false,
                    finalized: false,
                    _budget_guard: budget_guard,
                    backend: Arc::clone(&self.backend),
                    state: Arc::clone(&self.state),
                    transfers: Arc::clone(&self.transfers),
                    has_pending_local_offer: Arc::clone(&self.has_pending_local_offer),
                    history: Arc::clone(&self.history),
                    write_order: Arc::clone(&self.write_order),
                    rt_handle,
                })))
            }
        }
    }

    fn on_inbound_progress(&self, from: HostId, transfer_id: u64, bytes: u64, total: u64) {
        let ui_id = Self::inbound_ui_id(from, transfer_id);
        self.transfers.update_progress(&ui_id, bytes, total);
    }

    fn on_inline_text(
        &self,
        from: HostId,
        transfer_id: u64,
        seq: u64,
        plain: String,
        html: Option<String>,
    ) {
        let mark = self.history.take_mark(from, transfer_id);
        let cid = content_id_text(&plain, html.as_deref());
        self.apply_clipboard_if_current(from, seq, cid, ClipboardContent::Text { plain, html }, mark);
    }

    fn on_inline_image(&self, from: HostId, transfer_id: u64, seq: u64, png: Vec<u8>) {
        if png.len() as u64 >= TRACKED_INLINE_IMAGE_MIN_BYTES {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st
                .active_inbound
                .get(&from)
                .is_some_and(|a| a.transfer_id == transfer_id && !a.cancel.is_cancelled())
            {
                return;
            }
            st.active_inbound.remove(&from);
        }
        if let Err(err) = validate_png_bytes(&png) {
            tracing::warn!(
                %from,
                transfer_id,
                error = %err,
                "rejecting invalid or oversized inline clipboard PNG"
            );
            return;
        }
        let mark = self.history.take_mark(from, transfer_id);
        let cid = content_id_image(&png);
        self.apply_clipboard_if_current(from, seq, cid, ClipboardContent::Image { png }, mark);
    }

    fn on_inbound_finished(&self, from: HostId, transfer_id: u64, result: Result<(), String>) {
        if is_drag_transfer(transfer_id) {
            if let Some(drags) = self.drags_if_on() {
                return drags.inbound_finished(from, transfer_id, &result);
            }
        }
        // A transfer that failed has left its mark behind.
        self.history.take_mark(from, transfer_id);
        let ui_id = Self::inbound_ui_id(from, transfer_id);
        self.transfers.finish_with_state(
            &ui_id,
            match result.as_ref().map_err(String::as_str) {
                Ok(_) => TransferState::Done,
                Err("transfer cancelled") => TransferState::Cancelled,
                Err(_) => TransferState::Failed,
            },
        );

        let bulk_rt = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(reason) = &result {
                if let Some(f) = st.remote_files.as_ref().filter(|f| (f.from, f.transfer_id) == (from, transfer_id)) {
                    f.promise.fail(reason);
                }
            }
            if st
                .active_inbound
                .get(&from)
                .is_some_and(|a| a.transfer_id == transfer_id)
            {
                st.active_inbound.remove(&from);
            }
            st.bulk.as_ref().map(|b| b.runtime_handle().clone())
        };
        if let Some(rt) = bulk_rt {
            schedule_transfer_expiry(Arc::clone(&self.transfers), rt);
        }
    }
}

/// Streams incoming file chunks into a hidden staging directory inside `Downloads/Seam`, verifies
/// BLAKE3 per file, reuses identical existing files/dirs or commits into free `" (1)"` slots,
/// and puts the finalized file references onto the receiver's clipboard ONLY AFTER completion.
struct DiskBulkFileReceiver {
    from: HostId,
    transfer_id: u64,
    ui_id: String,
    downloads_dir: PathBuf,
    staging_dir: PathBuf,
    sanitized_paths: Vec<PathBuf>,
    entry_is_dir: Vec<bool>,
    entry_sizes: Vec<u64>,
    entry_hashes: Vec<[u8; 32]>,
    top_level_order: Vec<String>,
    current_file: Option<File>,
    current_index: usize,
    promise: Option<Arc<seam_clipboard::FilePromise>>,
    seq: u64,
    committed: bool,
    finalized: bool,
    _budget_guard: InboundBytesGuard,
    backend: Arc<dyn ClipboardBackend>,
    state: Arc<Mutex<ClipboardState>>,
    transfers: Arc<TransferTracker>,
    has_pending_local_offer: Arc<AtomicBool>,
    history: Arc<HistoryKeeper>,
    write_order: Arc<Mutex<()>>,
    rt_handle: Option<tokio::runtime::Handle>,
}

impl DiskBulkFileReceiver {
    fn clear_active_inbound(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .active_inbound
            .get(&self.from)
            .is_some_and(|a| a.transfer_id == self.transfer_id)
        {
            st.active_inbound.remove(&self.from);
        }
    }

    fn finalize_ui(&mut self, terminal: TransferState) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        self.transfers.finish_with_state(&self.ui_id, terminal);
        if let Some(ref rt) = self.rt_handle {
            schedule_transfer_expiry(Arc::clone(&self.transfers), rt.clone());
        }
    }
}

impl Drop for DiskBulkFileReceiver {
    fn drop(&mut self) {
        self.current_file = None;
        if !self.committed {
            if let Some(p) = &self.promise {
                p.fail("Clipboard transfer interrupted");
            }
            if let Err(err) = fs::remove_dir_all(&self.staging_dir) {
                tracing::warn!(path = %self.staging_dir.display(), error = %err, "failed to remove clipboard staging directory");
            }
        }
        if !self.finalized {
            self.clear_active_inbound();
            self.finalize_ui(TransferState::Cancelled);
        }
    }
}

impl BulkFileReceiver for DiskBulkFileReceiver {
    fn begin_entry(&mut self, entry_idx: usize, entry: &BulkFileEntry) -> Result<(), String> {
        let rel = self
            .sanitized_paths
            .get(entry_idx)
            .ok_or_else(|| "entry index out of bounds".to_string())?;
        let staged_target = self.staging_dir.join(rel);

        if entry.is_dir {
            // A promised tree declares parents first. Detect aliases on the target
            // filesystem (including canonically equivalent Unicode names on macOS).
            if self.promise.is_some() {
                fs::create_dir(&staged_target)
            } else {
                fs::create_dir_all(&staged_target)
            }
                .map_err(|e| format!("failed to create staged dir: {e}"))?;
            self.current_file = None;
            return Ok(());
        }

        if let Some(parent) = staged_target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create staged parent dir: {e}"))?;
        }
        let file =
            File::create_new(&staged_target).map_err(|e| format!("failed to create staged file: {e}"))?;
        self.current_file = Some(file);
        self.current_index = entry_idx;
        Ok(())
    }

    fn write_chunk(&mut self, data: &[u8]) -> Result<(), String> {
        let file = self
            .current_file
            .as_mut()
            .ok_or_else(|| "write_chunk without active file".to_string())?;
        file.write_all(data)
            .map_err(|e| format!("failed to write staged file chunk: {e}"))?;
        if let Some(p) = &self.promise {
            p.advance(self.current_index, data.len());
        }
        Ok(())
    }

    fn finish_entry(&mut self, entry_idx: usize, blake3: [u8; 32]) -> Result<(), String> {
        if let Some(mut file) = self.current_file.take() {
            file.flush()
                .map_err(|e| format!("failed to flush staged file: {e}"))?;
        }
        if let Some(slot) = self.entry_hashes.get_mut(entry_idx) {
            *slot = blake3;
        }
        Ok(())
    }

    fn commit(mut self: Box<Self>) -> Result<(), String> {
        // Arbitrate the last network chunk against cancellation before publishing any paths.
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let current = st
                .active_inbound
                .get(&self.from)
                .is_some_and(|a| a.transfer_id == self.transfer_id && !a.cancel.is_cancelled());
            if !current {
                return Err("cancelled clipboard transfer".into());
            }
            st.active_inbound.remove(&self.from);
        }
        self.current_file = None;
        let final_paths = commit_staged_roots(
            &self.staging_dir,
            &self.downloads_dir,
            &self.top_level_order,
            &self.sanitized_paths,
            &self.entry_is_dir,
            &self.entry_sizes,
            &self.entry_hashes,
        )?;
        let _ = fs::remove_dir_all(&self.staging_dir);
        self.committed = true;
        self.clear_active_inbound();

        if !final_paths.is_empty() {
            if let Some(promise) = &self.promise {
                promise.complete(final_paths.clone()).map_err(|err| err.to_string())?;
            }
            let max_bytes = self.entry_sizes.iter().sum();
            let publish_paths = max_bytes <= PREFETCH_BYTES
                || self.promise.as_ref().is_none_or(|p| p.eager_fallback());
            let local_cid = if publish_paths {
                LocalFiles::snapshot(&final_paths, max_bytes)
                    .ok()
                    .map(|files| files.id)
            } else {
                None
            };
            let write_order = Arc::clone(&self.write_order);
            let _order = write_order.lock().unwrap_or_else(|e| e.into_inner());
            let should_apply = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !st.enabled
                    || st
                        .latest_offer
                        .as_ref()
                        .is_some_and(|m| (m.seq, m.origin) > (self.seq, self.from))
                {
                    false
                } else if self.seq >= st.last_applied_seq {
                    st.last_applied_seq = self.seq;
                    st.lamport_seq = st.lamport_seq.max(self.seq);
                    // Record suppressed fingerprints BEFORE calling `backend.write()`!
                    st.suppressed_content_ids.clear();
                    let wire_cid = st
                        .remote_files
                        .as_ref()
                        .filter(|f| f.from == self.from && f.seq == self.seq)
                        .map(|f| f.id);
                    if let Some(cid) = local_cid {
                        st.suppressed_content_ids.insert(cid);
                    }
                    if let Some(cid) = wire_cid.or(local_cid) {
                        st.suppressed_content_ids.insert(cid);
                        st.peer_delivered.insert(self.from, cid);
                    }
                    st.local_content = None;
                    self.has_pending_local_offer.store(false, Ordering::Release);
                    true
                } else {
                    false
                }
            };
            if should_apply && publish_paths {
                match self
                    .backend
                    .write(&ClipboardContent::Files { paths: final_paths })
                {
                    Ok(()) => self.history.saw_something_else(),
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to put received file references on clipboard");
                    }
                }
            }
        }
        self.finalize_ui(TransferState::Done);
        Ok(())
    }

    fn abort(mut self: Box<Self>) {
        self.clear_active_inbound();
        self.finalize_ui(TransferState::Failed);
    }
}

/// Move every staged top-level file and folder into `downloads_dir`, reusing what is already
/// there with the same content and never overwriting anything else. Pastes and drags share it.
fn commit_staged_roots(
    staging_dir: &Path,
    downloads_dir: &Path,
    top_level_order: &[String],
    sanitized_paths: &[PathBuf],
    entry_is_dir: &[bool],
    entry_sizes: &[u64],
    entry_hashes: &[[u8; 32]],
) -> Result<Vec<PathBuf>, String> {
    let mut final_paths = Vec::with_capacity(top_level_order.len());

    for top in top_level_order {
        let staged_top = staging_dir.join(top);
        let staged_meta = fs::symlink_metadata(&staged_top)
            .map_err(|e| format!("missing staged clipboard root '{top}': {e}"))?;
        let committed = if staged_meta.is_file() {
            let idx = sanitized_paths
                .iter()
                .position(|p| p == Path::new(top))
                .ok_or_else(|| format!("missing file metadata for '{top}'"))?;
            commit_staged_file_dedup(
                &staged_top,
                downloads_dir,
                top,
                entry_sizes[idx],
                &entry_hashes[idx],
            )
            .map_err(|e| format!("failed to commit '{top}' into Downloads/Seam: {e}"))?
        } else {
            let mut dir_manifest: Vec<(PathBuf, bool, u64, [u8; 32])> = Vec::new();
            let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
            for idx in 0..sanitized_paths.len() {
                let Ok(sub) = sanitized_paths[idx].strip_prefix(top) else {
                    continue;
                };
                if sub.as_os_str().is_empty() {
                    continue;
                }
                // Include any implicit intermediate parent directories so manifest matches disk walk.
                let mut anc = sub.parent();
                while let Some(dir_rel) = anc {
                    if dir_rel.as_os_str().is_empty() {
                        break;
                    }
                    if seen_dirs.insert(dir_rel.to_path_buf()) {
                        dir_manifest.push((dir_rel.to_path_buf(), true, 0, [0u8; 32]));
                    }
                    anc = dir_rel.parent();
                }
                if entry_is_dir[idx] {
                    if seen_dirs.insert(sub.to_path_buf()) {
                        dir_manifest.push((sub.to_path_buf(), true, 0, [0u8; 32]));
                    }
                } else {
                    dir_manifest.push((
                        sub.to_path_buf(),
                        false,
                        entry_sizes[idx],
                        entry_hashes[idx],
                    ));
                }
            }
            commit_staged_dir_dedup(&staged_top, downloads_dir, top, &dir_manifest)
                .map_err(|e| format!("failed to commit dir '{top}' into Downloads/Seam: {e}"))?
        };

        final_paths.push(committed);
    }
    Ok(final_paths)
}

fn path_to_forward_slashes(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn transfer_tracker_throttles_progress_and_retains_done_snapshot() {
        let (tx, mut rx) = broadcast::channel(64);
        let tracker = TransferTracker::with_timing(
            tx,
            Duration::from_millis(200),
            Duration::from_millis(250),
        );
        let peer = Uuid::from_u128(9);

        tracker.insert(
            "out-1".into(),
            "video.mp4".into(),
            1000,
            peer,
            TransferDirection::Out,
            TransferState::Queued,
        );
        tracker.mark_active("out-1");

        // Drain initial 2 state-transition events (Queued + Active).
        let mut init_events = 0;
        while rx.try_recv().is_ok() {
            init_events += 1;
        }
        assert_eq!(init_events, 2);

        // Rapid progress burst (50 calls in < 20 ms) must be throttled (0 events within 250 ms).
        let mut emitted = 0;
        for i in 1..=50 {
            if tracker.update_progress("out-1", i * 10, 1000) {
                emitted += 1;
            }
        }
        assert_eq!(emitted, 0, "progress updates inside 250 ms window must be throttled");

        // After >= 250 ms, next progress update emits once.
        std::thread::sleep(Duration::from_millis(260));
        assert!(tracker.update_progress("out-1", 700, 1000));
        assert!(!tracker.update_progress("out-1", 750, 1000));

        // Finishing emits immediately regardless of throttle and keeps state == Done in snapshot!
        tracker.finish("out-1", true);
        let snap = tracker.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].state, TransferState::Done);
        assert_eq!(snap[0].bytes, 1000);
        assert_eq!(snap[0].direction, TransferDirection::Out);
        assert_eq!(snap[0].peer, peer);

        // After retention window expires, entry is pruned.
        std::thread::sleep(Duration::from_millis(220));
        assert!(tracker.snapshot().is_empty());
    }

    #[test]
    fn security_rejects_bad_seq_duplicate_paths_prefix_conflict_bad_png_and_enforces_concurrent_budget()
    {
        use seam_clipboard::MockClipboard;
        let (tx, _rx) = broadcast::channel(64);
        let downloads = std::env::temp_dir().join(format!("seam-cb-sec-{}", Uuid::new_v4()));
        let mock = Arc::new(MockClipboard::new());
        let local_id = Uuid::from_u128(1);
        let peer_id = Uuid::from_u128(2);

        // Max file size = 1 MiB.
        let mgr = ClipboardManager::new(
            local_id,
            Arc::clone(&mock) as Arc<dyn ClipboardBackend>,
            Some(downloads.clone()),
            true,
            1,
            tx.clone(),
        );
        let handler = DaemonBulkHandler {
            backend: Arc::clone(&mgr.backend),
            state: Arc::clone(&mgr.state),
            transfers: Arc::clone(&mgr.transfers),
            active_inbound_bytes: Arc::clone(&mgr.active_inbound_bytes),
            has_pending_local_offer: Arc::clone(&mgr.has_pending_local_offer),
            history: Arc::new(HistoryKeeper::new(broadcast::channel(8).0)),
            write_order: Arc::default(),
        };

        // 1. Out-of-range seq (u64::MAX) rejected for ClipboardOffer and bulk header.
        mgr.on_message(
            peer_id,
            Message::ClipboardOffer(ClipboardMeta {
                seq: u64::MAX,
                origin: peer_id,
                kind: ClipboardKind::Text,
                summary_name: "evil".into(),
                total_bytes: 5,
                file_count: 1,
            }),
        );
        assert_eq!(mgr.state.lock().unwrap().lamport_seq, 0);

        let bad_seq_hdr = BulkTransferHeader {
            transfer_id: 1,
            seq: u64::MAX,
            summary_name: "x".into(),
            total_bytes: 10,
            payload: BulkPayloadHeader::InlineText {
                plain_len: 10,
                html_len: 0,
            },
        };
        assert!(handler.accept_transfer(peer_id, &bad_seq_hdr).is_err());

        // 2. Non-PNG bytes rejected in on_inline_image (must NOT touch OS clipboard).
        handler.on_inline_image(peer_id, 2, 1, b"not a valid png".to_vec());
        assert!(mock.read().unwrap().is_none());

        // 3. Case-colliding duplicate paths and file/dir prefix conflicts rejected before disk I/O.
        let dup_hdr = BulkTransferHeader {
            transfer_id: 3,
            seq: 1,
            summary_name: "dup".into(),
            total_bytes: 10,
            payload: BulkPayloadHeader::Files {
                entries: vec![
                    BulkFileEntry {
                        rel_path: "Notes.txt".into(),
                        is_dir: false,
                        size: 5,
                    },
                    BulkFileEntry {
                        rel_path: "notes.txt".into(),
                        is_dir: false,
                        size: 5,
                    },
                ],
                total_bytes: 10,
            },
        };
        assert!(handler.accept_transfer(peer_id, &dup_hdr).is_err());

        let conflict_hdr = BulkTransferHeader {
            transfer_id: 4,
            seq: 1,
            summary_name: "conflict".into(),
            total_bytes: 10,
            payload: BulkPayloadHeader::Files {
                entries: vec![
                    BulkFileEntry {
                        rel_path: "foo".into(),
                        is_dir: false,
                        size: 5,
                    },
                    BulkFileEntry {
                        rel_path: "foo/bar.txt".into(),
                        is_dir: false,
                        size: 5,
                    },
                ],
                total_bytes: 10,
            },
        };
        assert!(handler.accept_transfer(peer_id, &conflict_hdr).is_err());

        // 4. Global concurrent inbound file-bytes budget prevents N concurrent transfers from
        //    exceeding max_file_bytes (1 MiB).
        let six_hundred_kib = 600 * 1024;
        let offer_file = |seq: u64, tid: u64, name: &str, size: u64| {
            mgr.on_message(
                peer_id,
                Message::ClipboardFileOffer {
                    meta: ClipboardMeta {
                        seq,
                        origin: peer_id,
                        kind: ClipboardKind::Files,
                        summary_name: name.into(),
                        total_bytes: size,
                        file_count: 1,
                    },
                    content_id: [seq as u8; 32],
                    transfer_id: tid,
                    offset: 0,
                    last: true,
                    entries: vec![seam_proto::PromisedEntry {
                        rel_path: name.into(),
                        is_dir: false,
                        size,
                        modified_ms: 0,
                    }],
                },
            );
        };
        let hdr_a = BulkTransferHeader {
            transfer_id: 10,
            seq: 2,
            summary_name: "a.bin".into(),
            total_bytes: six_hundred_kib,
            payload: BulkPayloadHeader::Files {
                entries: vec![BulkFileEntry {
                    rel_path: "a.bin".into(),
                    is_dir: false,
                    size: six_hundred_kib,
                }],
                total_bytes: six_hundred_kib,
            },
        };
        let hdr_b = BulkTransferHeader {
            transfer_id: 11,
            seq: 3,
            summary_name: "b.bin".into(),
            total_bytes: six_hundred_kib,
            payload: BulkPayloadHeader::Files {
                entries: vec![BulkFileEntry {
                    rel_path: "b.bin".into(),
                    is_dir: false,
                    size: six_hundred_kib,
                }],
                total_bytes: six_hundred_kib,
            },
        };
        offer_file(2, 10, "a.bin", six_hundred_kib);
        let rx_a = handler
            .accept_transfer(peer_id, &hdr_a)
            .expect("first 600 KiB transfer fits within 1 MiB budget")
            .expect("file receiver");
        offer_file(3, 11, "b.bin", six_hundred_kib);
        assert!(
            handler.accept_transfer(peer_id, &hdr_b).is_err(),
            "second concurrent 600 KiB transfer must exceed global 1 MiB budget"
        );
        // Dropping/aborting rx_a releases the budget AND removes its staging directory.
        rx_a.abort();
        let rx_b = handler
            .accept_transfer(peer_id, &hdr_b)
            .expect("budget released after abort")
            .expect("file receiver");
        rx_b.abort();

        // 5. TransferTracker caps entries to MAX_TRACKED_TRANSFERS.
        let tracker = TransferTracker::new(tx);
        for i in 0..(MAX_TRACKED_TRANSFERS + 25) {
            tracker.insert(
                format!("t-{i}"),
                "item\x00\nname".into(),
                100,
                peer_id,
                TransferDirection::In,
                TransferState::Active,
            );
        }
        let snap = tracker.snapshot();
        assert!(snap.len() <= MAX_TRACKED_TRANSFERS);
        assert!(snap.iter().all(|t| !t.name.contains('\0') && !t.name.contains('\n')));

        let _ = fs::remove_dir_all(&downloads);
    }

    #[test]
    fn transfer_tracker_prunes_completed_to_last_ten_and_cleans_up_peer_disconnect() {
        let (tx, _rx) = broadcast::channel(64);
        let tracker = TransferTracker::with_timing(
            tx,
            Duration::from_secs(60),
            Duration::from_millis(250),
        );
        let peer_a = Uuid::from_u128(10);
        let peer_b = Uuid::from_u128(20);

        // Insert and complete 15 transfers: only the newest MAX_FINISHED_TRANSFERS (10) remain!
        for i in 1..=15u32 {
            let id = format!("done-{i}");
            tracker.insert(
                id.clone(),
                format!("file-{i}.bin"),
                1024,
                peer_a,
                TransferDirection::In,
                TransferState::Active,
            );
            tracker.finish_with_state(&id, TransferState::Done);
            // Terminal states are idempotent: a follow-up Failed must not overwrite Done.
            tracker.finish_with_state(&id, TransferState::Failed);
        }

        let snap = tracker.snapshot();
        assert_eq!(snap.len(), MAX_FINISHED_TRANSFERS);
        assert_eq!(snap[0].id, "done-15");
        assert_eq!(snap[MAX_FINISHED_TRANSFERS - 1].id, "done-6");
        assert!(snap.iter().all(|t| t.state == TransferState::Done));

        // Active transfers for a disconnected peer transition immediately to Cancelled.
        tracker.insert(
            "active-a".into(),
            "movie.mp4".into(),
            10_000,
            peer_a,
            TransferDirection::In,
            TransferState::Active,
        );
        tracker.insert(
            "active-b".into(),
            "other.mp4".into(),
            10_000,
            peer_b,
            TransferDirection::Out,
            TransferState::Queued,
        );
        tracker.finish_active_for_peer(peer_a, TransferState::Cancelled);

        let snap2 = tracker.snapshot();
        assert_eq!(
            snap2.iter().find(|t| t.id == "active-a").map(|t| t.state),
            Some(TransferState::Cancelled)
        );
        assert_eq!(
            snap2.iter().find(|t| t.id == "active-b").map(|t| t.state),
            Some(TransferState::Queued)
        );
        // Completed/terminal count still capped to MAX_FINISHED_TRANSFERS (10).
        let terminal_count = snap2.iter().filter(|t| t.state.is_terminal()).count();
        assert_eq!(terminal_count, MAX_FINISHED_TRANSFERS);
    }

    #[test]
    fn inbound_file_receiver_drop_cancels_ui_and_rejects_duplicate_in_flight() {
        use seam_clipboard::MockClipboard;
        let (tx, _rx) = broadcast::channel(64);
        let downloads = std::env::temp_dir().join(format!("seam-cb-drop-{}", Uuid::new_v4()));
        let mock = Arc::new(MockClipboard::new());
        let local_id = Uuid::from_u128(101);
        let peer_id = Uuid::from_u128(102);

        let mgr = ClipboardManager::new(
            local_id,
            Arc::clone(&mock) as Arc<dyn ClipboardBackend>,
            Some(downloads.clone()),
            true,
            100,
            tx,
        );
        let handler = DaemonBulkHandler {
            backend: Arc::clone(&mgr.backend),
            state: Arc::clone(&mgr.state),
            transfers: Arc::clone(&mgr.transfers),
            active_inbound_bytes: Arc::clone(&mgr.active_inbound_bytes),
            has_pending_local_offer: Arc::clone(&mgr.has_pending_local_offer),
            history: Arc::new(HistoryKeeper::new(broadcast::channel(8).0)),
            write_order: Arc::default(),
        };

        let make_hdr = |tid: u64, seq: u64, name: &str| BulkTransferHeader {
            transfer_id: tid,
            seq,
            summary_name: name.into(),
            total_bytes: 16,
            payload: BulkPayloadHeader::Files {
                entries: vec![BulkFileEntry {
                    rel_path: name.into(),
                    is_dir: false,
                    size: 16,
                }],
                total_bytes: 16,
            },
        };

        // Start transfer seq=5 (with matching ClipboardFileOffer).
        mgr.on_message(
            peer_id,
            Message::ClipboardFileOffer {
                meta: ClipboardMeta {
                    seq: 5,
                    origin: peer_id,
                    kind: ClipboardKind::Files,
                    summary_name: "video.mp4".into(),
                    total_bytes: 16,
                    file_count: 1,
                },
                content_id: [5u8; 32],
                transfer_id: 1,
                offset: 0,
                last: true,
                entries: vec![seam_proto::PromisedEntry {
                    rel_path: "video.mp4".into(),
                    is_dir: false,
                    size: 16,
                    modified_ms: 0,
                }],
            },
        );
        let rx1 = handler
            .accept_transfer(peer_id, &make_hdr(1, 5, "video.mp4"))
            .expect("accept first")
            .expect("receiver");

        // Duplicate/stale seq <= 5 while in flight MUST be rejected!
        assert!(handler
            .accept_transfer(peer_id, &make_hdr(2, 5, "video.mp4"))
            .is_err());
        assert!(handler
            .accept_transfer(peer_id, &make_hdr(3, 4, "old.mp4"))
            .is_err());

        // Dropping rx1 without commit/abort (as when BulkNode select! cancels on disconnect)
        // MUST mark the UI transfer as Cancelled and clean up staging dir & active_inbound!
        drop(rx1);
        let snap = mgr.transfers_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].state, TransferState::Cancelled);
        assert!(mgr.state.lock().unwrap().active_inbound.is_empty());

        // Newer seq=6 now accepted cleanly, and seq=7 supersedes seq=6 (cancelling seq=6 UI entry).
        let send_offer = |tid: u64, seq: u64, name: &str| {
            mgr.on_message(
                peer_id,
                Message::ClipboardFileOffer {
                    meta: ClipboardMeta {
                        seq,
                        origin: peer_id,
                        kind: ClipboardKind::Files,
                        summary_name: name.into(),
                        total_bytes: 16,
                        file_count: 1,
                    },
                    content_id: [seq as u8; 32],
                    transfer_id: tid,
                    offset: 0,
                    last: true,
                    entries: vec![seam_proto::PromisedEntry {
                        rel_path: name.into(),
                        is_dir: false,
                        size: 16,
                        modified_ms: 0,
                    }],
                },
            );
        };
        send_offer(4, 6, "first.mp4");
        let rx2 = handler
            .accept_transfer(peer_id, &make_hdr(4, 6, "first.mp4"))
            .expect("accept seq 6")
            .expect("receiver");
        send_offer(5, 7, "newer.mp4");
        let rx3 = handler
            .accept_transfer(peer_id, &make_hdr(5, 7, "newer.mp4"))
            .expect("seq 7 supersedes seq 6")
            .expect("receiver");
        let snap2 = mgr.transfers_snapshot();
        let first_state = snap2
            .iter()
            .find(|t| t.name == "first.mp4")
            .map(|t| t.state);
        let newer_state = snap2
            .iter()
            .find(|t| t.name == "newer.mp4")
            .map(|t| t.state);
        assert_eq!(first_state, Some(TransferState::Cancelled));
        assert_eq!(newer_state, Some(TransferState::Active));

        rx2.abort();
        rx3.abort();
        // A queued cancellation can precede the header on the independent control socket.
        let cancel = Message::ClipboardCancel { origin: peer_id, transfer_id: 6, ack: false };
        mgr.on_message(Uuid::from_u128(103), cancel.clone());
        assert!(!mgr.state.lock().unwrap().cancelled_inbound.contains_key(&peer_id));
        mgr.on_message(peer_id, cancel);
        assert!(handler.accept_transfer(peer_id, &make_hdr(6, 8, "queued.mp4")).is_err());
        assert_eq!(mgr.active_inbound_bytes.load(Ordering::Relaxed), 0);
        assert!(fs::read_dir(&downloads).unwrap().next().is_none());
        let _ = fs::remove_dir_all(&downloads);
    }

    #[test]
    fn bounded_retries_with_backoff_stop_after_max_attempts() {
        use seam_clipboard::MockClipboard;
        let (tx, _rx) = broadcast::channel(64);
        let downloads = std::env::temp_dir().join(format!("seam-cb-retry-{}", Uuid::new_v4()));
        let mock = Arc::new(MockClipboard::new());
        let local_id = Uuid::from_u128(201);
        let peer_id = Uuid::from_u128(202);

        let mgr = ClipboardManager::new(
            local_id,
            Arc::clone(&mock) as Arc<dyn ClipboardBackend>,
            Some(downloads.clone()),
            true,
            100,
            tx,
        );
        {
            let mut st = mgr.state.lock().unwrap();
            st.max_push_attempts = 2;
            st.initial_retry_backoff = Duration::from_secs(3600);
        }
        mgr.start_watching();
        mgr.on_space_started(
            BulkNoiseAuth::Psk([7u8; 32]),
            Some(SocketAddr::from(([127, 0, 0, 1], 0))),
            0,
            Arc::new(|_, _| true),
            Arc::new(|_| {}),
        )
        .unwrap();

        // Prepare a real file, copy it, and register peer_id WITHOUT a peer endpoint (so dial
        // fails fast with NotConnected when peer isn't registered -> triggers bounded failure).
        let src_dir = std::env::temp_dir().join(format!("seam-cb-retry-src-{}", Uuid::new_v4()));
        fs::create_dir_all(&src_dir).unwrap();
        let f = src_dir.join("retry.bin");
        fs::write(&f, b"retry-test-bytes").unwrap();
        mock.set_external(ClipboardContent::Files { paths: vec![f] });

        // Observe each worker's result. Check its actual scheduled deadline, then expire it
        // explicitly so scheduler stalls cannot turn an immediate focus bounce into a retry.
        let attempt = |count: usize| {
            let started = Instant::now();
            mgr.on_active_host_changed(peer_id);
            while mgr.transfers_snapshot().iter().filter(|t| t.state == TransferState::Failed).count() < count {
                assert!(started.elapsed() < Duration::from_secs(10), "attempt {count} did not reach Failed");
                std::thread::sleep(Duration::from_millis(10));
            }
            let st = mgr.state.lock().unwrap();
            let fail = st.peer_failures.values().next().unwrap();
            assert_eq!(fail.attempts, count as u32);
            let backoff = st.initial_retry_backoff * (1 << (count - 1));
            assert!(fail.next_retry_at >= started + backoff);
            assert!(fail.next_retry_at <= Instant::now() + backoff);
        };
        let expire_backoff = || {
            mgr.state.lock().unwrap().peer_failures.values_mut().next().unwrap().next_retry_at = Instant::now();
        };

        attempt(1);
        mgr.on_active_host_changed(peer_id);
        assert_eq!(mgr.transfers_snapshot().len(), 1);
        expire_backoff();
        attempt(2);
        expire_backoff();
        for _ in 0..5 {
            mgr.on_active_host_changed(peer_id);
        }
        assert_eq!(
            mgr.transfers_snapshot().len(),
            2,
            "failed transfer must give up after max_push_attempts"
        );

        mgr.shutdown();
        let _ = fs::remove_dir_all(&downloads);
        let _ = fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn clipboard_rejects_ceiling_and_huge_jump_seqs() {
        use seam_clipboard::MockClipboard;
        let local_id = Uuid::from_u128(0xC1);
        let peer_id = Uuid::from_u128(0xC2);
        let mock = Arc::new(MockClipboard::new());
        let (events_tx, _) = broadcast::channel(16);
        let downloads = std::env::temp_dir().join(format!("seam-cb-seq-{}", Uuid::new_v4()));
        let mgr = ClipboardManager::new(
            local_id,
            mock,
            Some(downloads.clone()),
            true,
            2048,
            events_tx,
        );

        // Offer at MAX_WIRE_SEQ must be rejected.
        mgr.on_message(
            peer_id,
            Message::ClipboardOffer(ClipboardMeta {
                seq: MAX_WIRE_SEQ,
                origin: peer_id,
                kind: ClipboardKind::Text,
                summary_name: "text".into(),
                total_bytes: 5,
                file_count: 0,
            }),
        );
        assert_eq!(mgr.state.lock().unwrap().lamport_seq, 0);

        // Offer jumping unreasonably far ahead must be rejected.
        mgr.on_message(
            peer_id,
            Message::ClipboardOffer(ClipboardMeta {
                seq: seam_core::MAX_COUNTER_JUMP + 1,
                origin: peer_id,
                kind: ClipboardKind::Text,
                summary_name: "text".into(),
                total_bytes: 5,
                file_count: 0,
            }),
        );
        assert_eq!(mgr.state.lock().unwrap().lamport_seq, 0);

        // Legitimate catch-up jump within MAX_COUNTER_JUMP is accepted.
        mgr.on_message(
            peer_id,
            Message::ClipboardOffer(ClipboardMeta {
                seq: 1_000_000,
                origin: peer_id,
                kind: ClipboardKind::Text,
                summary_name: "text".into(),
                total_bytes: 5,
                file_count: 0,
            }),
        );
        assert_eq!(mgr.state.lock().unwrap().lamport_seq, 1_000_000);

        // Local next_seq never reaches MAX_WIRE_SEQ.
        {
            let mut st = mgr.state.lock().unwrap();
            st.lamport_seq = MAX_WIRE_SEQ - 1;
            assert_eq!(st.next_seq(), MAX_WIRE_SEQ - 1);
        }

        mgr.shutdown();
        let _ = fs::remove_dir_all(&downloads);
    }

    #[test]
    fn unsolicited_small_bulk_files_rejected_and_offers_rate_limited() {
        use seam_clipboard::MockClipboard;
        let local_id = Uuid::from_u128(0xD1);
        let peer_a = Uuid::from_u128(0xD2);
        let peer_b = Uuid::from_u128(0xD3);
        let mock = Arc::new(MockClipboard::new());
        let (events_tx, _) = broadcast::channel(64);
        let downloads = std::env::temp_dir().join(format!("seam-cb-0807-{}", Uuid::new_v4()));
        let mgr = ClipboardManager::new(
            local_id,
            mock,
            Some(downloads.clone()),
            true,
            100,
            events_tx,
        );
        let handler = DaemonBulkHandler {
            backend: Arc::clone(&mgr.backend),
            state: Arc::clone(&mgr.state),
            transfers: Arc::clone(&mgr.transfers),
            active_inbound_bytes: Arc::clone(&mgr.active_inbound_bytes),
            has_pending_local_offer: Arc::clone(&mgr.has_pending_local_offer),
            history: Arc::new(HistoryKeeper::new(broadcast::channel(8).0)),
            write_order: Arc::default(),
        };

        let small_hdr = BulkTransferHeader {
            transfer_id: 1,
            seq: 1,
            summary_name: "small.txt".into(),
            total_bytes: 64,
            payload: BulkPayloadHeader::Files {
                entries: vec![BulkFileEntry {
                    rel_path: "small.txt".into(),
                    is_dir: false,
                    size: 64,
                }],
                total_bytes: 64,
            },
        };

        // 1. Unsolicited <= 32 MiB bulk Files transfer without prior offer MUST be rejected.
        assert!(
            handler.accept_transfer(peer_a, &small_hdr).is_err(),
            "unsolicited small bulk file transfer must be rejected"
        );

        // 2. Install a matching ClipboardFileOffer from peer_a.
        mgr.on_message(
            peer_a,
            Message::ClipboardFileOffer {
                meta: ClipboardMeta {
                    seq: 1,
                    origin: peer_a,
                    kind: ClipboardKind::Files,
                    summary_name: "small.txt".into(),
                    total_bytes: 64,
                    file_count: 1,
                },
                content_id: [1u8; 32],
                transfer_id: 1,
                offset: 0,
                last: true,
                entries: vec![seam_proto::PromisedEntry {
                    rel_path: "small.txt".into(),
                    is_dir: false,
                    size: 64,
                    modified_ms: 0,
                }],
            },
        );

        // Mismatched peer, seq, transfer_id, entry name, or total_bytes MUST be rejected.
        assert!(handler.accept_transfer(peer_b, &small_hdr).is_err());
        let mut wrong_seq = small_hdr.clone();
        wrong_seq.seq = 2;
        assert!(handler.accept_transfer(peer_a, &wrong_seq).is_err());
        let mut wrong_size = small_hdr.clone();
        wrong_size.total_bytes = 65;
        assert!(handler.accept_transfer(peer_a, &wrong_size).is_err());

        // Exact matching transfer IS accepted.
        let rx = handler
            .accept_transfer(peer_a, &small_hdr)
            .expect("matching small file transfer accepted")
            .expect("file receiver");
        drop(rx);

        // 3. Per-peer offer rate limit: after MAX_OFFERS_PER_WINDOW offers from peer_a,
        //    further offers from peer_a are dropped while peer_b is still accepted.
        for seq in 2..=(MAX_OFFERS_PER_WINDOW as u64 + 10) {
            mgr.on_message(
                peer_a,
                Message::ClipboardOffer(ClipboardMeta {
                    seq,
                    origin: peer_a,
                    kind: ClipboardKind::Text,
                    summary_name: "spam".into(),
                    total_bytes: 4,
                    file_count: 0,
                }),
            );
        }
        // peer_a already used 1 slot for the file offer above, so at most MAX_OFFERS_PER_WINDOW total.
        assert_eq!(
            mgr.state.lock().unwrap().lamport_seq,
            MAX_OFFERS_PER_WINDOW as u64
        );
        // peer_b is not rate-limited by peer_a's flood.
        mgr.on_message(
            peer_b,
            Message::ClipboardOffer(ClipboardMeta {
                seq: MAX_OFFERS_PER_WINDOW as u64 + 1,
                origin: peer_b,
                kind: ClipboardKind::Text,
                summary_name: "legit".into(),
                total_bytes: 5,
                file_count: 0,
            }),
        );
        assert_eq!(
            mgr.state.lock().unwrap().lamport_seq,
            MAX_OFFERS_PER_WINDOW as u64 + 1
        );

        mgr.shutdown();
        let _ = fs::remove_dir_all(&downloads);
    }
    #[test]
    fn restarted_peer_with_reset_seq_is_accepted_after_disconnect() {
        use seam_clipboard::MockClipboard;
        let local_id = Uuid::from_u128(0xE1);
        let peer_b = Uuid::from_u128(0xE2);
        let peer_c = Uuid::from_u128(0xE3);
        let mock = Arc::new(MockClipboard::new());
        let (events_tx, _) = broadcast::channel(64);
        let downloads = std::env::temp_dir().join(format!("seam-cb-restart-{}", Uuid::new_v4()));
        let mgr = ClipboardManager::new(
            local_id,
            mock.clone(),
            Some(downloads.clone()),
            true,
            100,
            events_tx,
        );
        let handler = DaemonBulkHandler {
            backend: Arc::clone(&mgr.backend),
            state: Arc::clone(&mgr.state),
            transfers: Arc::clone(&mgr.transfers),
            active_inbound_bytes: Arc::clone(&mgr.active_inbound_bytes),
            has_pending_local_offer: Arc::clone(&mgr.has_pending_local_offer),
            history: Arc::new(HistoryKeeper::new(broadcast::channel(8).0)),
            write_order: Arc::default(),
        };
        let offer = |from: HostId, seq: u64| {
            Message::ClipboardOffer(ClipboardMeta {
                seq,
                origin: from,
                kind: ClipboardKind::Text,
                summary_name: "text".into(),
                total_bytes: 4,
                file_count: 1,
            })
        };
        let text = |s: &str| ClipboardContent::Text {
            plain: s.into(),
            html: None,
        };

        // B copies and the content arrives here.
        mgr.on_message(peer_b, offer(peer_b, 5));
        handler.on_inline_text(peer_b, 1, 5, "old".into(), None);
        assert_eq!(mock.current(), Some(text("old")));

        // B restarts: its counter starts again from zero.
        mgr.on_peer_disconnected(peer_b);
        mgr.on_message(peer_b, offer(peer_b, 1));
        assert_eq!(
            mgr.state.lock().unwrap().latest_offer.as_ref().map(|m| (m.seq, m.origin)),
            Some((1, peer_b)),
            "the first offer of a restarted peer must replace its stale one"
        );
        handler.on_inline_text(peer_b, 1, 1, "new".into(), None);
        assert_eq!(mock.current(), Some(text("new")));
        // Our own counter keeps its height, so the next local copy still wins everywhere.
        assert_eq!(mgr.state.lock().unwrap().lamport_seq, 5);

        // A restarted peer's file offer is accepted too.
        mgr.on_peer_disconnected(peer_b);
        mgr.on_message(
            peer_b,
            Message::ClipboardFileOffer {
                meta: ClipboardMeta {
                    seq: 1,
                    origin: peer_b,
                    kind: ClipboardKind::Files,
                    summary_name: "a.txt".into(),
                    total_bytes: 3,
                    file_count: 1,
                },
                content_id: [7u8; 32],
                transfer_id: 1,
                offset: 0,
                last: true,
                entries: vec![seam_proto::PromisedEntry {
                    rel_path: "a.txt".into(),
                    is_dir: false,
                    size: 3,
                    modified_ms: 0,
                }],
            },
        );
        assert!(mgr.state.lock().unwrap().remote_files.is_some());

        // Three computers: C's newer offer stays current when B goes away, and B's low counter
        // does not displace it (C re-announces its offer to B, which lifts B's counter).
        mgr.on_message(peer_c, offer(peer_c, 9));
        mgr.on_peer_disconnected(peer_b);
        mgr.on_message(peer_b, offer(peer_b, 2));
        assert_eq!(
            mgr.state.lock().unwrap().latest_offer.as_ref().map(|m| (m.seq, m.origin)),
            Some((9, peer_c))
        );

        mgr.shutdown();
        let _ = fs::remove_dir_all(&downloads);
    }
}
