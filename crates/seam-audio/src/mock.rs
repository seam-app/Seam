//! Deterministic in-memory [`AudioBackend`] for automated unit and end-to-end tests.
//! Never touches OS audio hardware and never plays audible sound.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::{
    AudioBackend, AudioError, CaptureCallback, CaptureStream, PlaybackStream, FRAME_FLOATS,
};

struct MockAudioInner {
    capture_cb: Mutex<Option<CaptureCallback>>,
    capture_running: AtomicBool,
    playback_running: AtomicBool,
    permission_denied: AtomicBool,
    permission_requests: AtomicU64,
    played_frames: Mutex<Vec<[f32; FRAME_FLOATS]>>,
    played_cv: Condvar,
}

/// Controllable handle paired with a [`MockAudioBackend`].
#[derive(Clone)]
pub struct MockAudioHandle {
    inner: Arc<MockAudioInner>,
}

impl MockAudioHandle {
    /// Inject a chunk of 48 kHz stereo `f32` PCM samples as if captured from the OS loopback.
    pub fn push_capture_pcm(&self, pcm: &[f32]) -> bool {
        let mut cb = self.inner.capture_cb.lock().expect("mock capture cb");
        if let Some(ref mut f) = *cb {
            f(pcm);
            true
        } else {
            false
        }
    }

    pub fn is_capture_running(&self) -> bool {
        self.inner.capture_running.load(Ordering::Acquire)
    }

    pub fn is_playback_running(&self) -> bool {
        self.inner.playback_running.load(Ordering::Acquire)
    }

    pub fn set_permission_denied(&self, denied: bool) {
        self.inner
            .permission_denied
            .store(denied, Ordering::Release);
    }

    pub fn permission_request_count(&self) -> u64 {
        self.inner.permission_requests.load(Ordering::Acquire)
    }

    pub fn played_frames(&self) -> Vec<[f32; FRAME_FLOATS]> {
        self.inner
            .played_frames
            .lock()
            .expect("mock played_frames")
            .clone()
    }

    pub fn clear_played(&self) {
        self.inner
            .played_frames
            .lock()
            .expect("mock played_frames")
            .clear();
    }

    /// Wait until `pred(&played_frames)` returns `true` or `timeout` elapses.
    pub fn wait_for_played<F>(&self, timeout: Duration, mut pred: F) -> bool
    where
        F: FnMut(&[[f32; FRAME_FLOATS]]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.played_frames.lock().expect("mock played_frames");
        while !pred(&guard) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (g, res) = self
                .inner
                .played_cv
                .wait_timeout(guard, rem)
                .expect("played_cv wait");
            guard = g;
            if res.timed_out() && !pred(&guard) {
                return false;
            }
        }
        true
    }
}

/// In-memory [`AudioBackend`] for tests.
pub struct MockAudioBackend {
    inner: Arc<MockAudioInner>,
}

impl MockAudioBackend {
    pub fn with_handle() -> (MockAudioHandle, Arc<dyn AudioBackend>) {
        let inner = Arc::new(MockAudioInner {
            capture_cb: Mutex::new(None),
            capture_running: AtomicBool::new(false),
            playback_running: AtomicBool::new(false),
            permission_denied: AtomicBool::new(false),
            permission_requests: AtomicU64::new(0),
            played_frames: Mutex::new(Vec::new()),
            played_cv: Condvar::new(),
        });
        let handle = MockAudioHandle {
            inner: Arc::clone(&inner),
        };
        let backend: Arc<dyn AudioBackend> = Arc::new(Self { inner });
        (handle, backend)
    }
}

struct MockCaptureStream {
    inner: Arc<MockAudioInner>,
}

impl CaptureStream for MockCaptureStream {
    fn stop(&mut self) {
        self.inner.capture_running.store(false, Ordering::Release);
        *self.inner.capture_cb.lock().expect("mock capture cb") = None;
    }
}

impl Drop for MockCaptureStream {
    fn drop(&mut self) {
        self.stop();
    }
}

struct MockPlaybackStream {
    inner: Arc<MockAudioInner>,
}

impl PlaybackStream for MockPlaybackStream {
    fn write_frame(&mut self, pcm: &[f32; FRAME_FLOATS]) -> Result<(), AudioError> {
        let mut guard = self.inner.played_frames.lock().expect("mock played_frames");
        guard.push(*pcm);
        self.inner.played_cv.notify_all();
        Ok(())
    }

    fn stop(&mut self) {
        self.inner.playback_running.store(false, Ordering::Release);
    }
}

impl Drop for MockPlaybackStream {
    fn drop(&mut self) {
        self.stop();
    }
}

impl AudioBackend for MockAudioBackend {
    fn start_capture(
        &self,
        _mute_local: bool,
        on_pcm: CaptureCallback,
    ) -> Result<Box<dyn CaptureStream>, AudioError> {
        if self.inner.permission_denied.load(Ordering::Acquire) {
            return Err(AudioError::PermissionNeeded);
        }
        *self.inner.capture_cb.lock().expect("mock capture cb") = Some(on_pcm);
        self.inner.capture_running.store(true, Ordering::Release);
        Ok(Box::new(MockCaptureStream {
            inner: Arc::clone(&self.inner),
        }))
    }

    fn start_playback(&self) -> Result<Box<dyn PlaybackStream>, AudioError> {
        self.inner.playback_running.store(true, Ordering::Release);
        Ok(Box::new(MockPlaybackStream {
            inner: Arc::clone(&self.inner),
        }))
    }

    fn request_permission(&self) {
        self.inner
            .permission_requests
            .fetch_add(1, Ordering::AcqRel);
    }
}
