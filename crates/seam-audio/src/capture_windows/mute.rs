use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::silence::SILENCE_PEAK_THRESHOLD;

pub(super) trait Endpoint {
    fn muted(&self) -> io::Result<bool>;
    fn set_mute(&self, mute: bool) -> io::Result<bool>;
}

impl Endpoint for IAudioEndpointVolume {
    fn muted(&self) -> io::Result<bool> {
        unsafe { self.GetMute() }
            .map(|v| v.as_bool())
            .map_err(io::Error::other)
    }

    fn set_mute(&self, mute: bool) -> io::Result<bool> {
        // The projected method discards S_FALSE (already in the requested state).
        // Preserve it so a concurrent user mute cannot become ours to undo.
        let hr = unsafe { (self.vtable().SetMute)(self.as_raw(), mute.into(), std::ptr::null()) };
        hr.ok().map(|()| hr == S_OK).map_err(io::Error::other)
    }
}

fn marker_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!(
        "audio-mute-{}",
        blake3::hash(id.as_bytes()).to_hex()
    ))
}

// Deny other readers/writers while this process owns the mute, but allow unlinking the
// marker before closing it. A crash releases the handle and makes recovery possible.
fn marker_options() -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).share_mode(4); // FILE_SHARE_DELETE
    opts
}

fn restore(endpoint: &impl Endpoint, path: &Path) -> io::Result<()> {
    if endpoint.muted()? {
        endpoint.set_mute(false)?;
    }
    fs::remove_file(path)
}

fn recover_marker<E: Endpoint>(
    path: &Path,
    open_endpoint: impl FnOnce(&str) -> io::Result<E>,
) -> io::Result<()> {
    let mut file = marker_options().open(path)?;
    let Some(id) = read_marker(&mut file, path)? else {
        return fs::remove_file(path);
    };
    restore(&open_endpoint(&id)?, path)
}

fn read_marker(file: &mut File, path: &Path) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    // A partial ID, including an incomplete UTF-8 sequence, predates SetMute.
    Ok(String::from_utf8(bytes).ok().filter(|id| {
        !id.is_empty() && path.parent().is_some_and(|dir| marker_path(dir, id) == path)
    }))
}

pub fn recover_local_mute(dir: &Path) {
    let Ok(files) = fs::read_dir(dir) else { return };
    let paths = files.flatten().filter(|e| {
        e.file_name().to_str().is_some_and(|name| {
            name.strip_prefix("audio-mute-")
                .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        })
    });
    let mut paths = paths.peekable();
    if paths.peek().is_none() {
        return;
    }
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    if let Ok(enumerator) =
        unsafe { CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) }
    {
        for entry in paths {
            let result = recover_marker(&entry.path(), |id| unsafe {
                enumerator
                    .GetDevice(&HSTRING::from(id))
                    .and_then(|dev| dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None))
                    .map_err(io::Error::other)
            });
            if let Err(err) = result {
                tracing::debug!(error = %err, "deferred Windows endpoint mute recovery");
            }
        }
    }
    if initialized {
        unsafe { CoUninitialize() };
    }
}

/// Own the endpoint, crash marker and probe on one COM-initialized control thread.
/// Capture sends only a signal-present bit and stops scanning once the probe settles.
pub(super) struct MuteMonitor {
    samples: Option<flume::Sender<(bool, Instant)>>,
    observing: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl MuteMonitor {
    pub fn start(dir: &Path, id: &str, unsupported: Arc<AtomicBool>) -> io::Result<Self> {
        let (tx, rx) = flume::bounded(8);
        let observing = Arc::new(AtomicBool::new(true));
        let watch = Arc::clone(&observing);
        let dir = dir.to_owned();
        let id = id.to_owned();
        let worker = std::thread::Builder::new()
            .name("seam-endpoint-mute".into())
            .spawn(move || {
                let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
                let run = || -> io::Result<()> {
                    let enumerator: IMMDeviceEnumerator =
                        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                            .map_err(io::Error::other)?;
                    let endpoint: IAudioEndpointVolume = unsafe {
                        enumerator
                            .GetDevice(&HSTRING::from(id.as_str()))
                            .and_then(|dev| dev.Activate(CLSCTX_ALL, None))
                            .map_err(io::Error::other)?
                    };
                    let mut mute = LocalMute::new(endpoint, &dir, &id, &unsupported)?;
                    watch.store(mute.armed, Ordering::Release);
                    while let Ok((audible, at)) = rx.recv() {
                        if rx.is_disconnected() {
                            break;
                        }
                        mute.observe(audible, at);
                        watch.store(mute.armed || mute.probe.is_some(), Ordering::Release);
                    }
                    Ok(())
                };
                if !initialized || run().is_err() {
                    unsupported.store(true, Ordering::Release);
                }
                watch.store(false, Ordering::Release);
                if initialized {
                    unsafe { CoUninitialize() };
                }
            })?;
        Ok(Self {
            samples: Some(tx),
            observing,
            worker: Some(worker),
        })
    }

    pub fn observe(&self, pcm: &[f32], now: Instant) {
        if self.observing.load(Ordering::Acquire) {
            let audible = pcm.iter().any(|s| s.abs() >= SILENCE_PEAK_THRESHOLD);
            if let Some(tx) = &self.samples {
                let _ = tx.try_send((audible, now));
            }
        }
    }
}

impl Drop for MuteMonitor {
    fn drop(&mut self) {
        self.samples.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) struct LocalMute<'a, E: Endpoint> {
    endpoint: E,
    id: &'a str,
    path: PathBuf,
    owned: Option<File>,
    armed: bool,
    probe: Option<Instant>,
    unsupported: &'a AtomicBool,
}

impl<'a, E: Endpoint> LocalMute<'a, E> {
    pub(super) fn new(
        endpoint: E,
        dir: &Path,
        id: &'a str,
        unsupported: &'a AtomicBool,
    ) -> io::Result<Self> {
        let path = marker_path(dir, id);
        // A device absent at startup may just have reappeared.
        if path.exists() {
            let mut file = marker_options().open(&path)?;
            if read_marker(&mut file, &path)?.as_deref() == Some(id) {
                restore(&endpoint, &path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
        let armed = !endpoint.muted()?;
        Ok(Self {
            endpoint,
            id,
            path,
            owned: None,
            armed,
            probe: None,
            unsupported,
        })
    }

    fn observe(&mut self, audible: bool, now: Instant) {
        if !self.armed && self.probe.is_none() {
            return;
        }
        if let Some(start) = self.probe {
            // Ignore the first 20 ms: packets already in the WASAPI buffer can predate mute.
            let elapsed = now.saturating_duration_since(start);
            if elapsed >= Duration::from_millis(20) && audible {
                self.probe = None;
            } else if elapsed >= Duration::from_millis(120) {
                self.probe = None;
                self.release();
                self.unsupported.store(true, Ordering::Release);
            }
        } else if audible {
            self.armed = false;
            match self.mute() {
                Ok(()) if self.owned.is_some() => self.probe = Some(Instant::now().max(now)),
                Ok(()) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "could not mute Windows render endpoint");
                    self.unsupported.store(true, Ordering::Release);
                }
            }
        }
    }

    fn mute(&mut self) -> io::Result<()> {
        if self.endpoint.muted()? {
            return Ok(());
        }
        let mut file = marker_options().create_new(true).open(&self.path)?;
        let result = (|| {
            file.write_all(self.id.as_bytes())?;
            file.sync_all()?;
            self.endpoint.set_mute(true)
        })();
        if matches!(result, Ok(true)) {
            self.owned = Some(file);
        } else {
            let _ = fs::remove_file(&self.path);
        }
        result.map(|_| ())
    }

    fn release(&mut self) {
        if self.owned.is_some() {
            match restore(&self.endpoint, &self.path) {
                Ok(()) => self.owned = None,
                Err(err) => tracing::warn!(error = %err, "could not restore Windows endpoint mute"),
            }
        }
    }
}

impl<E: Endpoint> Drop for LocalMute<'_, E> {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct MockEndpoint {
        muted: Cell<bool>,
        calls: RefCell<Vec<bool>>,
    }

    impl Endpoint for &MockEndpoint {
        fn muted(&self) -> io::Result<bool> {
            Ok(self.muted.get())
        }

        fn set_mute(&self, mute: bool) -> io::Result<bool> {
            self.calls.borrow_mut().push(mute);
            Ok(self.muted.replace(mute) != mute)
        }
    }

    fn with_dir(test: impl FnOnce(&Path)) {
        let dir = std::env::temp_dir().join(format!(
            "seam-mute-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&dir).unwrap();
        test(&dir);
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn mute_restores_only_owned_endpoints_and_checks_continuing_signal() {
        with_dir(|dir| {
            let endpoint = MockEndpoint::default();
            let unsupported = AtomicBool::new(false);
            for initially_muted in [false, true] {
                endpoint.muted.set(initially_muted);
                endpoint.calls.borrow_mut().clear();
                {
                    let mut mute = LocalMute::new(&endpoint, dir, "speaker", &unsupported).unwrap();
                    mute.observe(false, Instant::now());
                    assert!(endpoint.calls.borrow().is_empty());
                    mute.observe(true, Instant::now());
                    assert!(endpoint.muted.get());
                    let now = Instant::now();
                    mute.observe(true, now + Duration::from_millis(30));
                    mute.observe(false, now + Duration::from_millis(200));
                    assert!(!unsupported.load(Ordering::Acquire));
                }
                assert_eq!(endpoint.muted.get(), initially_muted);
                let expected: &[bool] = if initially_muted { &[] } else { &[true, false] };
                assert_eq!(endpoint.calls.borrow().as_slice(), expected);
            }
        });
    }

    #[test]
    fn a_busy_mute_worker_cannot_block_capture_or_queue_pcm() {
        let (tx, rx) = flume::bounded(1);
        let observing = Arc::new(AtomicBool::new(true));
        let monitor = MuteMonitor {
            samples: Some(tx),
            observing: Arc::clone(&observing),
            worker: None,
        };
        let now = Instant::now();
        monitor.observe(&[0.5], now);
        monitor.observe(&[], now + Duration::from_millis(20));
        assert_eq!(rx.try_recv().unwrap(), (true, now));
        monitor.observe(&[], now);
        assert_eq!(rx.try_recv().unwrap(), (false, now));
        observing.store(false, Ordering::Release);
        monitor.observe(&[0.5], now);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn incomplete_marker_does_not_unmute_user_on_reattachment() {
        with_dir(|dir| {
            let path = marker_path(dir, "speaker");
            fs::write(&path, [0xf0]).unwrap();
            let endpoint = MockEndpoint::default();
            endpoint.muted.set(true);
            let unsupported = AtomicBool::new(false);
            let _mute = LocalMute::new(&endpoint, dir, "speaker", &unsupported).unwrap();
            assert!(endpoint.calls.borrow().is_empty());
            assert!(!path.exists());
        });
    }

    #[test]
    fn silent_loopback_restores_local_playback_without_remuting() {
        with_dir(|dir| {
            let endpoint = MockEndpoint::default();
            let unsupported = AtomicBool::new(false);
            let mut mute = LocalMute::new(&endpoint, dir, "speaker", &unsupported).unwrap();
            mute.observe(true, Instant::now());
            let now = Instant::now();
            mute.observe(true, now); // queued pre-mute packet
            mute.observe(false, now + Duration::from_millis(121));
            mute.observe(true, now + Duration::from_millis(150));
            assert!(unsupported.load(Ordering::Acquire));
            assert_eq!(*endpoint.calls.borrow(), [true, false]);
        });
    }

    #[test]
    fn crash_recovery_uses_saved_endpoint_and_skips_live_owner() {
        with_dir(|dir| {
            let endpoint = MockEndpoint::default();
            let unsupported = AtomicBool::new(false);
            let path = marker_path(dir, "old speakers");
            let mut mute = LocalMute::new(&endpoint, dir, "old speakers", &unsupported).unwrap();
            mute.observe(true, Instant::now());
            assert!(recover_marker(&path, |_| Ok(&endpoint)).is_err());
            // Simulate process exit closing handles without running the restore path.
            drop(mute.owned.take());
            drop(mute);
            assert!(recover_marker::<&MockEndpoint>(
                &path,
                |_| Err(io::ErrorKind::NotFound.into())
            )
            .is_err());
            assert!(path.exists());
            recover_marker(&path, |id| {
                assert_eq!(id, "old speakers");
                Ok(&endpoint)
            })
            .unwrap();
            assert_eq!(*endpoint.calls.borrow(), [true, false]);
            assert!(!path.exists());
        });
    }
}
