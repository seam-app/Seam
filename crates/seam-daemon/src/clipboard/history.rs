//! Clipboard history: feeds [`ClipboardHistory`] from the clipboard sync and puts items back.
//!
//! What the history may keep is decided by the store itself (`seam_clipboard::history`). This
//! module decides *when* it is asked: only inside a Space with the option on, for this computer's
//! own copies after the sync's echo guards, and for received content after it was written.
//!
//! The history has its own lock, which is never held while the clipboard state, the system
//! clipboard or the network is used. Input threads never take it.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use seam_clipboard::history::{
    ClipboardHistory, HistoryCandidate, HistoryItem, HistoryKey, HistorySource, Recorded,
};
use seam_clipboard::ClipboardContent;
use seam_proto::HostId;
use tokio::sync::broadcast;

use super::{ClipboardManager, EngineEvent};

/// How often a history that is not empty is checked for items past their age.
const EXPIRY_CHECK: Duration = Duration::from_secs(60);
/// Transfers whose mark is remembered until their content is here. More than can be under way.
const MAX_PENDING_MARKS: usize = 64;

/// What the sending computer says about inline content.
///
/// The receiving computer cannot see the marks of a password manager: they are not part of what
/// is synced. The sender therefore names the transfer. The name is a free text of the encrypted
/// bulk header that every version sends and that no version acts on, so nothing changes on the
/// wire. An older Seam uses the plain names and cannot say that it looked for a mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CopyMark {
    /// The sender looked and found no mark.
    Ordinary,
    Private,
    /// From a version that does not look. Not kept.
    Unknown,
}

const TEXT: &str = "Text";
const ORDINARY_TEXT: &str = "Copied text";
const PRIVATE_TEXT: &str = "Private text";
const IMAGE: &str = "Image.png";
const ORDINARY_IMAGE: &str = "Copied image.png";
const PRIVATE_IMAGE: &str = "Private image.png";

impl CopyMark {
    /// The name for the bulk header. `None` for files, which keep their own.
    pub(super) fn transfer_name(content: &ClipboardContent, private: bool) -> Option<&'static str> {
        match (content, private) {
            (ClipboardContent::Text { .. }, false) => Some(ORDINARY_TEXT),
            (ClipboardContent::Text { .. }, true) => Some(PRIVATE_TEXT),
            (ClipboardContent::Image { .. }, false) => Some(ORDINARY_IMAGE),
            (ClipboardContent::Image { .. }, true) => Some(PRIVATE_IMAGE),
            (ClipboardContent::Files { .. }, _) => None,
        }
    }

    pub(super) fn of_transfer(name: &str) -> Self {
        match name {
            ORDINARY_TEXT | ORDINARY_IMAGE => Self::Ordinary,
            PRIVATE_TEXT | PRIVATE_IMAGE => Self::Private,
            _ => Self::Unknown,
        }
    }

    /// The name the transfer list shows, the same as before there were marks.
    pub(super) fn display_name(name: &str) -> &str {
        match name {
            ORDINARY_TEXT | PRIVATE_TEXT => TEXT,
            ORDINARY_IMAGE | PRIVATE_IMAGE => IMAGE,
            other => other,
        }
    }
}

/// Permission to record one copy. It is taken before the content is read and is void once the
/// history was wiped, so content read before "off" cannot arrive after it.
#[derive(Clone, Copy)]
pub(super) struct Ticket(u64);

#[derive(Default)]
struct Inner {
    store: ClipboardHistory,
    wanted: bool,
    in_space: bool,
    epoch: u64,
    worker_running: bool,
    stop: bool,
    marks: VecDeque<(HostId, u64, CopyMark)>,
    /// Received content that must not be listed and that is on the clipboard now, as a hash. The
    /// system holds it without any mark, and may announce it again at any time. This is the one
    /// thing remembered while the history is off, and it survives a wipe: otherwise switching
    /// the history on at such a moment could list a password.
    unlisted: Option<HistoryKey>,
}

struct Shared {
    inner: Mutex<Inner>,
    wake: Condvar,
    events: broadcast::Sender<EngineEvent>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn changed(&self) {
        let _ = self.events.send(EngineEvent::ClipboardHistoryChanged);
    }
}

pub(super) struct HistoryKeeper {
    shared: Arc<Shared>,
}

impl HistoryKeeper {
    pub(super) fn new(events: broadcast::Sender<EngineEvent>) -> Self {
        let shared = Shared { inner: Mutex::default(), wake: Condvar::new(), events };
        Self { shared: Arc::new(shared) }
    }

    /// The option. Switching it off wipes.
    pub(super) fn set_wanted(&self, wanted: bool) {
        self.update(|inner| inner.wanted = wanted);
    }

    /// Entering and leaving a Space. Leaving wipes.
    pub(super) fn set_in_space(&self, in_space: bool) {
        self.update(|inner| inner.in_space = in_space);
    }

    fn update(&self, change: impl FnOnce(&mut Inner)) {
        let mut inner = self.shared.lock();
        change(&mut inner);
        let enabled = inner.wanted && inner.in_space;
        let switched = inner.store.set_enabled(enabled);
        if switched {
            inner.epoch += 1;
            inner.marks.clear();
            // The worker of a disabled history ends by itself.
            self.shared.wake.notify_all();
        }
        drop(inner);
        if switched {
            self.shared.changed();
        }
    }

    /// `None` while nothing may be recorded.
    pub(super) fn ticket(&self) -> Option<Ticket> {
        let inner = self.shared.lock();
        inner.store.enabled().then_some(Ticket(inner.epoch))
    }

    fn with_ticket<T>(&self, ticket: Ticket, act: impl FnOnce(&mut Inner) -> T) -> Option<T> {
        let mut inner = self.shared.lock();
        (inner.store.enabled() && inner.epoch == ticket.0).then(|| act(&mut inner))
    }

    /// The clipboard holds `content` now.
    pub(super) fn record(&self, ticket: Ticket, content: &Arc<ClipboardContent>, source: HistorySource) {
        let Some(candidate) = HistoryCandidate::new(Arc::clone(content)) else {
            self.with_ticket(ticket, |inner| inner.store.saw_something_else());
            return;
        };
        let recorded = self.with_ticket(ticket, |inner| {
            if inner.unlisted == Some(candidate.key()) {
                inner.store.saw(candidate.key());
                return Recorded::Refused;
            }
            inner.unlisted = None;
            let recorded = inner.store.record(candidate, source, now_ms());
            if matches!(recorded, Recorded::Added(_) | Recorded::Moved(_)) {
                self.start_worker(inner);
            }
            recorded
        });
        if let Some(Recorded::Added(_) | Recorded::Moved(_)) = recorded {
            self.shared.changed();
        }
    }

    /// The clipboard holds content its owner marked as private.
    pub(super) fn refuse(&self, ticket: Ticket, content: &ClipboardContent) {
        let Some(key) = HistoryKey::of(content) else { return };
        if self.with_ticket(ticket, |inner| inner.store.refuse(key)) == Some(true) {
            self.shared.changed();
        }
    }

    /// Whether `content` is already known to be unlisted or refused (e.g. a secret received
    /// earlier and now sitting unmarked on this clipboard), so it must never be re-published as
    /// ordinary to other computers.
    pub(super) fn must_stay_private(&self, content: &ClipboardContent) -> bool {
        {
            let inner = self.shared.lock();
            if inner.unlisted.is_none() && !inner.store.has_refused() {
                return false;
            }
        }
        let Some(key) = HistoryKey::of(content) else { return false };
        let inner = self.shared.lock();
        inner.unlisted == Some(key) || inner.store.is_refused(key)
    }

    /// The clipboard holds files, or nothing the history could keep.
    pub(super) fn saw_something_else(&self) {
        let mut inner = self.shared.lock();
        inner.unlisted = None;
        inner.store.saw_something_else();
    }

    /// A transfer begins; its content arrives later, without the header.
    pub(super) fn announce(&self, from: HostId, transfer_id: u64, mark: CopyMark) {
        let mut inner = self.shared.lock();
        if !inner.store.enabled() {
            return;
        }
        inner.marks.retain(|(host, id, _)| (*host, *id) != (from, transfer_id));
        inner.marks.push_back((from, transfer_id, mark));
        if inner.marks.len() > MAX_PENDING_MARKS {
            inner.marks.pop_front();
        }
    }

    /// The mark of a transfer, once. Unknown when nothing was announced.
    pub(super) fn take_mark(&self, from: HostId, transfer_id: u64) -> CopyMark {
        let mut inner = self.shared.lock();
        let found = inner.marks.iter().position(|(host, id, _)| (*host, *id) == (from, transfer_id));
        found.and_then(|at| inner.marks.remove(at)).map_or(CopyMark::Unknown, |(_, _, mark)| mark)
    }

    /// Received content is about to be written. What must not be listed is noted before that, so
    /// nothing that follows from the write can list it.
    pub(super) fn before_remote_write(&self, mark: CopyMark, content: &ClipboardContent) {
        if mark == CopyMark::Ordinary {
            return;
        }
        let key = HistoryKey::of(content);
        let mut inner = self.shared.lock();
        inner.unlisted = key;
        let Some(key) = key else { return };
        let mut removed = false;
        if mark == CopyMark::Private {
            removed = inner.store.refuse(key);
        } else {
            inner.store.saw(key);
        }
        drop(inner);
        if removed {
            self.shared.changed();
        }
    }

    /// Makes thumbnails and drops items past their age. Runs only while the history is on and
    /// something was copied.
    fn start_worker(&self, inner: &mut Inner) {
        if inner.worker_running {
            self.shared.wake.notify_all();
            return;
        }
        let shared = Arc::clone(&self.shared);
        let started = std::thread::Builder::new().name("seam-clip-history".into()).spawn(move || {
            seam_net::set_current_thread_low_priority();
            work(&shared);
        });
        match started {
            Ok(_) => inner.worker_running = true,
            Err(error) => tracing::warn!(%error, "no clipboard history worker: no thumbnails"),
        }
    }
}

impl Drop for HistoryKeeper {
    fn drop(&mut self) {
        let mut inner = self.shared.lock();
        inner.stop = true;
        inner.store.set_enabled(false);
        self.shared.wake.notify_all();
    }
}

fn work(shared: &Shared) {
    let mut inner = shared.lock();
    loop {
        if inner.stop || !inner.store.enabled() {
            inner.worker_running = false;
            return;
        }
        if let Some(job) = inner.store.take_thumbnail_job() {
            drop(inner);
            let thumbnail = job.run();
            let id = job.id;
            // A picture over the cap lives only in this job.
            drop(job);
            inner = shared.lock();
            if thumbnail.is_some_and(|png| inner.store.set_thumbnail(id, png)) {
                shared.changed();
            }
            continue;
        }
        if inner.store.expire(now_ms()) {
            shared.changed();
        }
        inner = if inner.store.is_empty() {
            shared.wake.wait(inner).unwrap_or_else(|e| e.into_inner())
        } else {
            shared.wake.wait_timeout(inner, EXPIRY_CHECK).unwrap_or_else(|e| e.into_inner()).0
        };
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

impl ClipboardManager {
    /// The option `clipboardHistory`.
    pub fn set_history(&self, wanted: bool) {
        self.history.set_wanted(wanted);
    }

    /// Newest first, each with its age in milliseconds. Empty while the history is off.
    pub fn history(&self) -> Vec<(HistoryItem, u64)> {
        let now = now_ms();
        let items = self.history.shared.lock().store.list(now);
        items.into_iter().map(|item| { let age = now.saturating_sub(item.at_ms); (item, age) }).collect()
    }

    /// Put an item back on the clipboard. It is then offered to the other computers exactly like
    /// a copy made here. The error names no content.
    pub fn restore_from_history(&self, id: u64) -> Result<()> {
        // Received content is written under the same lock: whichever comes second is what both
        // the clipboard and the top of the list show.
        let _order = self.write_order.lock().unwrap_or_else(|e| e.into_inner());
        let (content, prev_last_seen) = {
            let mut inner = self.history.shared.lock();
            let prev_last_seen = inner.store.last_seen();
            let content = inner.store.restore(id, now_ms())?;
            (content, prev_last_seen)
        };
        self.history.shared.changed();
        if let Err(error) = self.backend.write(&content) {
            tracing::warn!(%error, "could not put a history item on the clipboard");
            self.history.shared.lock().store.set_last_seen(prev_last_seen);
            return Err(anyhow!("The clipboard is busy. Try again."));
        }
        self.history.shared.lock().unlisted = None;
        self.publish_local(content, None, false, true);
        Ok(())
    }

    pub fn remove_from_history(&self, id: u64) {
        if self.history.shared.lock().store.remove(id) {
            self.history.shared.changed();
        }
    }

    pub fn clear_history(&self) {
        if self.history.shared.lock().store.clear() {
            self.history.shared.changed();
        }
    }
}

#[cfg(test)]
mod tests;
