//! Noticing a system drag of files, without reading anything before the cursor crosses.
//!
//! The crossing asks [`DragBackend::probe`], which answers from an atomic and never waits. The
//! paths are read only once the crossing is decided. See "Dragging files" in
//! ARCHITECTURE.md. No real backend exists yet: Windows and macOS answer [`DragProbe::None`], so the
//! crossing behaves as it always did.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Result};

/// What the system is dragging right now, as far as it can be told without reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragProbe {
    /// No drag, or one that carries no files with a path.
    None,
    /// A drag that carries files.
    Files,
    /// A drag whose content is not known yet. The crossing treats it as [`DragProbe::None`].
    Unknown,
}

impl DragProbe {
    const fn code(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Files => 1,
            Self::Unknown => 2,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Files,
            2 => Self::Unknown,
            _ => Self::None,
        }
    }
}

/// The system's drag, seen from the computer that has the files.
pub trait DragBackend: Send + Sync {
    /// One atomic load. Safe on the capture thread.
    fn probe(&self) -> DragProbe;
    /// The paths of the files being dragged. May block; never on an input thread.
    fn read_paths(&self) -> Result<Vec<PathBuf>>;
    /// End the system's drag here so that nothing is dropped on this computer and no source
    /// can read a move (drop into Seam's own window, then Esc).
    fn end_source_drag(&self) -> Result<()>;
}

/// The backend of a system on which Seam cannot see a drag (today: every real one).
#[derive(Debug, Default)]
pub struct NoDrag;

impl DragBackend for NoDrag {
    fn probe(&self) -> DragProbe {
        DragProbe::None
    }

    fn read_paths(&self) -> Result<Vec<PathBuf>> {
        bail!("no drag is visible on this system")
    }

    fn end_source_drag(&self) -> Result<()> {
        Ok(())
    }
}

/// The drag backend of this system. Not built yet for any: see the module text.
pub fn native_drag_backend() -> Box<dyn DragBackend> {
    Box::new(NoDrag)
}

/// A drag that tests start, read and end by hand.
#[derive(Debug, Default)]
pub struct MockDrag {
    probe: AtomicU8,
    paths: Mutex<Vec<PathBuf>>,
    reads: AtomicUsize,
    ended: AtomicUsize,
}

impl MockDrag {
    pub fn new() -> Self {
        Self::default()
    }

    /// The user starts dragging these files.
    pub fn begin_files(&self, paths: Vec<PathBuf>) {
        *self.paths.lock().unwrap_or_else(|e| e.into_inner()) = paths;
        self.probe.store(DragProbe::Files.code(), Ordering::Release);
    }

    /// The user starts dragging something whose kind is not known yet (or never will be).
    pub fn begin_unknown(&self) {
        self.paths.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.probe.store(DragProbe::Unknown.code(), Ordering::Release);
    }

    /// The system's drag is over (dropped, cancelled, or ended by Seam).
    pub fn finish(&self) {
        self.paths.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.probe.store(DragProbe::None.code(), Ordering::Release);
    }

    /// How often the paths were read: nothing may read them before the crossing.
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::Acquire)
    }

    /// How often Seam ended the drag.
    pub fn ended(&self) -> usize {
        self.ended.load(Ordering::Acquire)
    }
}

impl DragBackend for MockDrag {
    fn probe(&self) -> DragProbe {
        DragProbe::from_code(self.probe.load(Ordering::Acquire))
    }

    fn read_paths(&self) -> Result<Vec<PathBuf>> {
        self.reads.fetch_add(1, Ordering::AcqRel);
        if self.probe() != DragProbe::Files {
            bail!("no files are being dragged");
        }
        Ok(self.paths.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    fn end_source_drag(&self) -> Result<()> {
        self.ended.fetch_add(1, Ordering::AcqRel);
        self.finish();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_backends_see_no_drag_yet() {
        let native = native_drag_backend();
        assert_eq!(native.probe(), DragProbe::None);
        assert!(native.read_paths().is_err());
        assert!(native.end_source_drag().is_ok());
    }

    #[test]
    fn the_mock_drag_is_probed_without_reading_and_ended_once() {
        let drag = MockDrag::new();
        assert_eq!(drag.probe(), DragProbe::None);
        assert!(drag.read_paths().is_err());

        drag.begin_unknown();
        assert_eq!(drag.probe(), DragProbe::Unknown);
        assert!(drag.read_paths().is_err());

        drag.begin_files(vec![PathBuf::from("one"), PathBuf::from("two")]);
        let reads = drag.reads();
        for _ in 0..1000 {
            assert_eq!(drag.probe(), DragProbe::Files);
        }
        assert_eq!(drag.reads(), reads, "probing reads nothing");
        assert_eq!(drag.read_paths().unwrap().len(), 2);

        drag.end_source_drag().unwrap();
        assert_eq!((drag.ended(), drag.probe()), (1, DragProbe::None));
        assert!(drag.read_paths().is_err());
    }
}
