//! In-memory mock clipboard backend for deterministic headless tests (never touches OS clipboard).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::{ClipboardBackend, ClipboardContent, MarkedContent};

type WatchCallback = Box<dyn Fn() + Send + Sync>;

struct MockClipboardInner {
    promise: Mutex<Option<Arc<crate::FilePromise>>>,
    promised: Condvar,
    content: Mutex<Option<ClipboardContent>>,
    /// The content carries the mark of a password manager.
    private: AtomicBool,
    writes: Mutex<Vec<ClipboardContent>>,
    /// For each of `writes`, whether Seam asked for the private marks.
    write_marks: Mutex<Vec<bool>>,
    writes_cv: Condvar,
    watch_cb: Mutex<Option<WatchCallback>>,
    /// When `true`, `write()` also invokes `watch_cb`, simulating an OS clipboard listener
    /// (such as Windows Clipboard History or macOS `pboard`) bumping the clipboard sequence
    /// number after Seam wrote to the clipboard.
    echo_on_write: AtomicBool,
    promises_unavailable: AtomicBool,
    fail_writes: AtomicBool,
}

/// Thread-safe in-memory [`ClipboardBackend`] that never touches the host OS clipboard.
#[derive(Clone, Default)]
pub struct MockClipboard {
    inner: Arc<MockClipboardInner>,
}

impl Default for MockClipboardInner {
    fn default() -> Self {
        Self {
            promise: Mutex::default(),
            promised: Condvar::new(),
            content: Mutex::new(None),
            private: AtomicBool::new(false),
            writes: Mutex::new(Vec::new()),
            write_marks: Mutex::new(Vec::new()),
            writes_cv: Condvar::new(),
            watch_cb: Mutex::new(None),
            echo_on_write: AtomicBool::new(false),
            promises_unavailable: AtomicBool::new(false),
            fail_writes: AtomicBool::new(false),
        }
    }
}

impl MockClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable simulated OS echo notifications on [`ClipboardBackend::write`].
    ///
    /// When enabled, every `write()` fires the registered watcher callback — reproducing the
    /// real Windows 11 / macOS scenario where an external clipboard service bumps the sequence
    /// number immediately after Seam updates the clipboard.
    pub fn set_echo_on_write(&self, enabled: bool) {
        self.inner.echo_on_write.store(enabled, Ordering::Release);
    }

    /// Simulate a spurious OS clipboard change notification without altering the clipboard
    /// content (e.g. Windows Clipboard History or macOS Universal Clipboard touching metadata).
    pub fn trigger_spurious_change(&self) {
        let cb_guard = self.inner.watch_cb.lock().expect("mock clipboard watch_cb");
        if let Some(cb) = cb_guard.as_ref() {
            cb();
        }
    }

    /// Simulate an external user copy (e.g. Ctrl+C / Cmd+C): replaces the clipboard content AND
    /// fires the registered watcher callback if any.
    pub fn set_external(&self, content: ClipboardContent) {
        self.copy(content, false);
    }

    /// Simulate a copy that a password manager marked as private.
    pub fn set_external_private(&self, content: ClipboardContent) {
        self.copy(content, true);
    }

    fn copy(&self, content: ClipboardContent, private: bool) {
        self.inner.promise.lock().unwrap().take();
        {
            let mut slot = self.inner.content.lock().expect("mock clipboard content");
            *slot = Some(content);
            self.inner.private.store(private, Ordering::Release);
        }
        let cb_guard = self.inner.watch_cb.lock().expect("mock clipboard watch_cb");
        if let Some(cb) = cb_guard.as_ref() {
            cb();
        }
    }

    /// Simulate a platform where delayed pasteboard registration fails.
    pub fn set_promises_unavailable(&self, unavailable: bool) {
        self.inner.promises_unavailable.store(unavailable, Ordering::Release);
    }

    /// Simulate a busy OS clipboard where [`ClipboardBackend::write`] fails.
    pub fn set_fail_writes(&self, fail: bool) {
        self.inner.fail_writes.store(fail, Ordering::Release);
    }

    pub fn promise(&self) -> Option<Arc<crate::FilePromise>> {
        self.inner.promise.lock().unwrap().clone()
    }

    pub fn wait_for_promise(&self, timeout: Duration) -> bool {
        let slot = self.inner.promise.lock().unwrap();
        self.inner
            .promised
            .wait_timeout_while(slot, timeout, |slot| slot.is_none())
            .unwrap()
            .0
            .is_some()
    }

    /// Inspect the current clipboard content without triggering callbacks.
    pub fn current(&self) -> Option<ClipboardContent> {
        self.inner
            .content
            .lock()
            .expect("mock clipboard content")
            .clone()
    }

    /// Return a snapshot of every write performed by Seam via [`ClipboardBackend::write`].
    pub fn writes(&self) -> Vec<ClipboardContent> {
        self.inner
            .writes
            .lock()
            .expect("mock clipboard writes")
            .clone()
    }

    /// For every write, in order, whether Seam wrote it with the private marks.
    pub fn write_marks(&self) -> Vec<bool> {
        let _writes = self.inner.writes.lock().expect("mock clipboard writes");
        self.inner.write_marks.lock().expect("mock clipboard write marks").clone()
    }

    /// Every write with its mark, read in one step.
    pub fn marked_writes(&self) -> Vec<(ClipboardContent, bool)> {
        let writes = self.inner.writes.lock().expect("mock clipboard writes");
        let marks = self.inner.write_marks.lock().expect("mock clipboard write marks");
        writes.iter().cloned().zip(marks.iter().copied()).collect()
    }

    /// Whether the clipboard holds content with a private mark now, set by a copy or by Seam.
    pub fn current_is_private(&self) -> bool {
        let slot = self.inner.content.lock().expect("mock clipboard content");
        slot.is_some() && self.inner.private.load(Ordering::Acquire)
    }

    /// Total number of writes performed via [`ClipboardBackend::write`].
    pub fn write_count(&self) -> usize {
        self.inner
            .writes
            .lock()
            .expect("mock clipboard writes")
            .len()
    }

    /// Clear recorded Seam writes (does not alter current clipboard content).
    pub fn clear_writes(&self) {
        let mut writes = self.inner.writes.lock().expect("mock clipboard writes");
        writes.clear();
        self.inner.write_marks.lock().expect("mock clipboard write marks").clear();
    }

    /// Block until `pred(&writes)` returns `true` or `timeout` elapses.
    pub fn wait_for_writes<F>(&self, timeout: Duration, mut pred: F) -> bool
    where
        F: FnMut(&[ClipboardContent]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.writes.lock().expect("mock clipboard writes");
        while !pred(&guard) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (g, res) = self
                .inner
                .writes_cv
                .wait_timeout(guard, rem)
                .expect("mock clipboard cv");
            guard = g;
            if res.timed_out() && !pred(&guard) {
                return false;
            }
        }
        true
    }
}

impl ClipboardBackend for MockClipboard {
    fn read_marked(&self) -> Result<Option<MarkedContent>> {
        let slot = self.inner.content.lock().expect("mock clipboard content");
        let private = self.inner.private.load(Ordering::Acquire);
        Ok(slot.clone().map(|content| MarkedContent { content, private }))
    }

    fn offer_files(&self, promise: Arc<crate::FilePromise>) -> Result<()> {
        if self.inner.promises_unavailable.load(Ordering::Acquire) { anyhow::bail!("mock promise registration failed"); }
        self.inner.content.lock().unwrap().take();
        *self.inner.promise.lock().unwrap() = Some(promise);
        self.inner.promised.notify_all();
        if self.inner.echo_on_write.load(Ordering::Acquire) {
            self.trigger_spurious_change();
        }
        Ok(())
    }

    fn write_marked(&self, content: &ClipboardContent, private: bool) -> Result<()> {
        if self.inner.fail_writes.load(Ordering::Acquire) {
            anyhow::bail!("mock clipboard write failed");
        }
        self.inner.promise.lock().unwrap().take();
        {
            let mut slot = self.inner.content.lock().expect("mock clipboard content");
            *slot = Some(content.clone());
            // As on a real system: the marks Seam set are what the next read finds.
            self.inner.private.store(private, Ordering::Release);
        }
        {
            let mut writes = self.inner.writes.lock().expect("mock clipboard writes");
            writes.push(content.clone());
            self.inner.write_marks.lock().expect("mock clipboard write marks").push(private);
            self.inner.writes_cv.notify_all();
        }
        if self.inner.echo_on_write.load(Ordering::Acquire) {
            let cb_guard = self.inner.watch_cb.lock().expect("mock clipboard watch_cb");
            if let Some(cb) = cb_guard.as_ref() {
                cb();
            }
        }
        Ok(())
    }

    fn start_watch(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Result<()> {
        let mut slot = self.inner.watch_cb.lock().expect("mock clipboard watch_cb");
        *slot = Some(on_change);
        Ok(())
    }

    fn stop_watch(&self) {
        let mut slot = self.inner.watch_cb.lock().expect("mock clipboard watch_cb");
        *slot = None;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn mock_clipboard_ignores_own_writes_and_notifies_external() {
        let mock = MockClipboard::new();
        let notifications = Arc::new(AtomicUsize::new(0));
        let n_cb = Arc::clone(&notifications);
        mock.start_watch(Box::new(move || {
            n_cb.fetch_add(1, Ordering::SeqCst);
        }))
        .unwrap();

        mock.write(&ClipboardContent::Text {
            plain: "from seam".into(),
            html: None,
        })
        .unwrap();
        assert_eq!(notifications.load(Ordering::SeqCst), 0);
        assert_eq!(mock.write_count(), 1);

        mock.set_external(ClipboardContent::Text {
            plain: "from user".into(),
            html: None,
        });
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        assert_eq!(
            mock.read().unwrap(),
            Some(ClipboardContent::Text {
                plain: "from user".into(),
                html: None,
            })
        );

        mock.stop_watch();
        mock.set_external(ClipboardContent::Text {
            plain: "after stop".into(),
            html: None,
        });
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_private_write_is_read_back_as_private_and_an_ordinary_one_is_not() {
        let mock = MockClipboard::new();
        let text = |plain: &str| ClipboardContent::Text { plain: plain.into(), html: None };
        mock.write_marked(&text("secret"), true).unwrap();
        assert!(mock.read_marked().unwrap().unwrap().private);
        assert!(mock.current_is_private());
        mock.write(&text("plain")).unwrap();
        assert!(!mock.read_marked().unwrap().unwrap().private);
        mock.set_external_private(text("copied"));
        assert!(mock.current_is_private());
        assert_eq!(mock.write_marks(), [true, false]);
        assert_eq!(mock.writes(), [text("secret"), text("plain")]);
        assert_eq!(mock.marked_writes(), [(text("secret"), true), (text("plain"), false)]);
        mock.clear_writes();
        assert!(mock.write_marks().is_empty());
    }
}
