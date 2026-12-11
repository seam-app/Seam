//! Disk-backed rendezvous between synchronous OS paste calls and the bulk receiver.
//! Readers own independent cursors. Only bytes acknowledged by the disk writer are readable.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use seam_proto::PromisedEntry;

const STALL_TIMEOUT: Duration = Duration::from_secs(60);

struct Progress {
    requested: bool,
    fallback: bool,
    staging: Option<PathBuf>,
    bytes: Vec<u64>,
    final_paths: Option<Vec<PathBuf>>,
    error: Option<String>,
    generation: u64,
}

pub struct FilePromise {
    pub entries: Vec<PromisedEntry>,
    roots: Vec<String>,
    start: Box<dyn Fn() -> bool + Send + Sync>,
    cancel: Option<Box<dyn Fn() + Send + Sync>>,
    progress: Mutex<Progress>,
    changed: Condvar,
}

impl FilePromise {
    /// Entries have been validated by the daemon. Parents precede their children.
    pub fn new(
        entries: Vec<PromisedEntry>,
        start: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        let roots = entries
            .iter()
            .filter(|e| !e.rel_path.contains('/'))
            .map(|e| e.rel_path.clone())
            .collect();
        let bytes = vec![0; entries.len()];
        Self {
            entries,
            roots,
            start: Box::new(start),
            cancel: None,
            progress: Mutex::new(Progress {
                requested: false,
                fallback: false,
                staging: None,
                bytes,
                final_paths: None,
                error: None,
                generation: 0,
            }),
            changed: Condvar::new(),
        }
    }

    pub fn with_cancel(mut self, cancel: impl Fn() + Send + Sync + 'static) -> Self {
        self.cancel = Some(Box::new(cancel));
        self
    }

    fn lock_progress(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The OS abandoned extraction or stopped receiving data. Wake all readers and cancel
    /// the matching network job outside the progress lock.
    pub fn abort(&self, reason: &str) {
        let mut p = self.lock_progress();
        if p.final_paths.is_some() || p.error.is_some() {
            return;
        }
        p.error = Some(reason.to_owned());
        self.changed.notify_all();
        drop(p);
        if let Some(cancel) = &self.cancel {
            cancel();
        }
    }

    pub fn roots(&self) -> &[String] {
        &self.roots
    }

    pub fn failed(&self) -> bool {
        self.lock_progress().error.is_some()
    }
    pub fn completed(&self) -> bool {
        self.lock_progress().final_paths.is_some()
    }
    pub fn requested(&self) -> bool {
        self.lock_progress().requested
    }
    pub fn eager_fallback(&self) -> bool {
        self.lock_progress().fallback
    }
    pub fn use_eager_fallback(&self) {
        self.lock_progress().fallback = true;
    }

    pub fn request(&self) -> Result<()> {
        let mut p = self.lock_progress();
        if let Some(e) = &p.error {
            bail!("{e}");
        }
        if !p.requested {
            p.requested = true;
            drop(p);
            if !(self.start)() {
                self.fail("Clipboard source unavailable");
                bail!("Clipboard source unavailable");
            }
        }
        Ok(())
    }

    pub fn receiving(&self, dir: &Path) {
        let mut p = self.lock_progress();
        p.requested = true;
        p.staging = Some(dir.to_owned());
        p.generation += 1;
        self.changed.notify_all();
    }

    pub fn advance(&self, index: usize, bytes: usize) {
        let mut p = self.lock_progress();
        if let Some(slot) = p.bytes.get_mut(index) {
            *slot = slot.saturating_add(bytes as u64);
        }
        p.generation += 1;
        self.changed.notify_all();
    }

    pub fn complete(&self, paths: Vec<PathBuf>) -> Result<()> {
        let mut p = self.lock_progress();
        if let Some(reason) = &p.error {
            bail!("{reason}");
        }
        p.final_paths = Some(paths);
        self.changed.notify_all();
        Ok(())
    }

    pub fn fail(&self, reason: &str) {
        let mut p = self.lock_progress();
        if p.final_paths.is_none() && p.error.is_none() {
            p.error = Some(reason.to_owned());
            self.changed.notify_all();
        }
    }

    fn wait<T>(
        &self,
        stall_timeout: Duration,
        mut ready: impl FnMut(&Progress) -> Result<Option<T>>,
    ) -> Result<T> {
        self.request()?;
        let mut p = self.lock_progress();
        loop {
            if let Some(e) = &p.error {
                bail!("{e}");
            }
            if let Some(value) = ready(&p)? {
                return Ok(value);
            }
            let generation = p.generation;
            let (next, timeout) = self
                .changed
                .wait_timeout_while(p, stall_timeout, |p| {
                    p.generation == generation && p.final_paths.is_none() && p.error.is_none()
                })
                .unwrap_or_else(|e| e.into_inner());
            p = next;
            if timeout.timed_out()
                && p.generation == generation
                && p.final_paths.is_none()
                && p.error.is_none()
            {
                let reason = "Timed out waiting for clipboard source";
                p.error = Some(reason.into());
                self.changed.notify_all();
                drop(p);
                if let Some(cancel) = &self.cancel {
                    cancel();
                }
                bail!("{reason}");
            }
        }
    }

    pub fn paths(&self) -> Result<Vec<PathBuf>> {
        self.wait(STALL_TIMEOUT, |p| Ok(p.final_paths.clone()))
    }

    pub fn read_at(&self, index: usize, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let entry = self
            .entries
            .get(index)
            .ok_or_else(|| anyhow!("invalid clipboard file index"))?;
        if entry.is_dir {
            bail!("cannot read a directory");
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let opened = self.wait(STALL_TIMEOUT, |p| {
            let (path, available) = if let Some(paths) = &p.final_paths {
                if offset >= entry.size {
                    return Ok(Some(None));
                }
                let (root, sub) = entry
                    .rel_path
                    .split_once('/')
                    .unwrap_or((&entry.rel_path, ""));
                let idx = self
                    .roots
                    .iter()
                    .position(|r| r == root)
                    .ok_or_else(|| anyhow!("missing clipboard root"))?;
                let base = paths
                    .get(idx)
                    .ok_or_else(|| anyhow!("missing committed file"))?;
                (
                    if sub.is_empty() {
                        base.clone()
                    } else {
                        base.join(sub)
                    },
                    entry.size,
                )
            } else {
                // Keep the last byte pending until the digest and commit succeed. A client
                // reading exactly the advertised length must observe a late integrity failure.
                let available = p
                    .bytes
                    .get(index)
                    .copied()
                    .unwrap_or(0)
                    .min(entry.size.saturating_sub(1));
                if available <= offset {
                    return Ok(None);
                }
                let staging = p
                    .staging
                    .as_ref()
                    .ok_or_else(|| anyhow!("missing clipboard staging directory"))?;
                (staging.join(&entry.rel_path), available)
            };
            match File::open(path) {
                Ok(file) => Ok(Some(Some((
                    file,
                    (available - offset).min(buf.len() as u64) as usize,
                )))),
                Err(e) if p.final_paths.is_none() && e.kind() == std::io::ErrorKind::NotFound => {
                    Ok(None)
                }
                Err(e) => Err(e.into()),
            }
        })?;
        let Some((mut file, len)) = opened else {
            return Ok(0);
        };
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut buf[..len])?;
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn stalled_paste_cancels_once_and_wakes_other_consumers() {
        let cancelled = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&cancelled);
        let promise = Arc::new(FilePromise::new(vec![], || true).with_cancel(move || {
            count.fetch_add(1, Ordering::Relaxed);
        }));
        let other = Arc::clone(&promise);
        let reader = std::thread::spawn(move || other.paths());
        let result = promise.wait(Duration::from_millis(20), |p| Ok(p.final_paths.clone()));
        assert!(result.unwrap_err().to_string().contains("Timed out"));
        assert!(reader.join().unwrap().is_err());
        assert!(promise.complete(vec![]).is_err());
        assert!(!promise.completed());
        assert_eq!(cancelled.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn paste_reads_available_bytes_then_observes_cancellation_before_eof() {
        let dir = std::env::temp_dir().join(format!("seam-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file"), b"abcd").unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let promise = Arc::new(FilePromise::new(
            vec![PromisedEntry {
                rel_path: "file".into(),
                size: 8,
                is_dir: false,
                modified_ms: 0,
            }],
            move || {
                count.fetch_add(1, Ordering::Relaxed);
                true
            },
        ));
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        promise.request().unwrap();
        promise.receiving(&dir);
        promise.advance(0, 4);
        let mut buf = [0; 8];
        assert_eq!(promise.read_at(0, 0, &mut buf).unwrap(), 4);
        assert_eq!(&buf[..4], b"abcd");
        let reader = promise.clone();
        let pending = std::thread::spawn(move || reader.read_at(0, 4, &mut buf));
        promise.fail("transfer cancelled");
        assert!(pending
            .join()
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("cancelled"));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        std::fs::remove_file(dir.join("file")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn poisoned_progress_mutex_does_not_panic() {
        let promise = Arc::new(FilePromise::new(vec![], || true));
        let poisoned = Arc::clone(&promise);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.progress.lock().unwrap();
            panic!("intentional poison");
        })
        .join();
        assert!(promise.progress.is_poisoned());
        assert!(!promise.failed());
        assert!(!promise.completed());
        assert!(!promise.requested());
        promise.fail("recovered after poison");
        assert!(promise.failed());
        assert!(promise.paths().is_err());
    }
}
