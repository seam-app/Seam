//! Bounded disk read-ahead on the bulk runtime's blocking pool. The network task retains file
//! order, while the next few small files can open, read and hash concurrently.
use std::io::{self, Read};

use super::{OutboundFileSource, OutboundFileSpec, BULK_CHUNK_SIZE};

/// Stable volume/file ID and modification time, obtained without reading file contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskStamp {
    pub modified_ns: u128,
    pub file_id: u128,
}

impl DiskStamp {
    pub fn for_path(path: &std::path::Path, dir: bool, size: u64) -> io::Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::*;
            let file = std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
            Self::from_file(&file, dir, size)
        }
        #[cfg(unix)]
        {
            Self::from_unix(std::fs::symlink_metadata(path)?, dir, size)
        }
    }

    fn from_file(file: &std::fs::File, dir: bool, size: u64) -> io::Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::*;
            let meta = file.metadata()?;
            if meta.file_type().is_symlink() {
                return Err(io::Error::other("clipboard source is a symbolic link"));
            }
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let id = (u128::from(info.dwVolumeSerialNumber) << 64)
                | (u128::from(info.nFileIndexHigh) << 32)
                | u128::from(info.nFileIndexLow);
            Self::from_meta(meta, dir, size, id)
        }
        #[cfg(unix)]
        {
            Self::from_unix(file.metadata()?, dir, size)
        }
    }

    #[cfg(unix)]
    fn from_unix(meta: std::fs::Metadata, dir: bool, size: u64) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let id = (u128::from(meta.dev()) << 64) | u128::from(meta.ino());
        Self::from_meta(meta, dir, size, id)
    }

    fn from_meta(meta: std::fs::Metadata, dir: bool, size: u64, file_id: u128) -> io::Result<Self> {
        if meta.is_dir() != dir || (!dir && (!meta.is_file() || meta.len() != size)) {
            return Err(io::Error::other("clipboard source changed"));
        }
        let modified_ns = meta
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Ok(Self {
            file_id,
            modified_ns,
        })
    }
}

pub(super) enum Part {
    Bytes(Vec<u8>),
    Digest([u8; 32]),
}

pub(super) struct DiskRead {
    pub parts: flume::Receiver<io::Result<Part>>,
    pub recycle: flume::Sender<Vec<u8>>,
}

pub(super) fn prefetch(spec: &OutboundFileSpec) -> Option<DiskRead> {
    if spec.is_dir {
        return None;
    }
    let (path, expected) = match &spec.source {
        Some(OutboundFileSource::Disk(path)) => (path, None),
        Some(OutboundFileSource::PromisedDisk(path, stamp)) => (path, Some(*stamp)),
        _ => return None,
    };
    let path = path.clone();
    let size = spec.size;
    let (send, parts) = flume::bounded(2);
    let (recycle, buffers) = flume::bounded(2);
    // Two chunk buffers allow the disk worker to prepare the next read while Noise sends
    // the previous chunk. Dropping either channel releases a worker parked on cancellation.
    for _ in 0..size.div_ceil(BULK_CHUNK_SIZE as u64).min(2) {
        recycle
            .send(vec![0; size.min(BULK_CHUNK_SIZE as u64) as usize])
            .ok()?;
    }
    tokio::task::spawn_blocking(move || {
        let read = || -> io::Result<()> {
            let mut file = std::fs::File::open(path)?;
            let verify = |file: &std::fs::File| -> io::Result<()> {
                if let Some(stamp) = expected {
                    if DiskStamp::from_file(file, false, size)? != stamp {
                        return Err(io::Error::other("clipboard source changed since copy"));
                    }
                }
                Ok(())
            };
            verify(&file)?;
            let mut remaining = size;
            let mut hash = blake3::Hasher::new();
            while remaining > 0 {
                let Ok(mut buf) = buffers.recv() else {
                    return Ok(());
                };
                buf.truncate(remaining.min(BULK_CHUNK_SIZE as u64) as usize);
                file.read_exact(&mut buf)?;
                hash.update(&buf);
                remaining -= buf.len() as u64;
                if send.send(Ok(Part::Bytes(buf))).is_err() {
                    return Ok(());
                }
            }
            verify(&file)?;
            let _ = send.send(Ok(Part::Digest(*hash.finalize().as_bytes())));
            Ok(())
        };
        if let Err(error) = read() {
            let _ = send.send(Err(error));
        }
    });
    Some(DiskRead { parts, recycle })
}
