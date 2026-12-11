//! Explorer's virtual-file clipboard object. The listener STA owns the object and pumps calls.
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::{implement, w, Interface, Ref, Result, BOOL, HRESULT};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::OleSetClipboard;
use windows::Win32::UI::Shell::*;

use crate::{encode_dropfiles_wide, FilePromise, PromisedEntry};

pub(super) fn marker() -> u32 {
    unsafe { RegisterClipboardFormatW(w!("Seam.FilePromise")) }
}

fn descriptors(entries: &[PromisedEntry]) -> Option<Vec<u8>> {
    let mut bytes = (entries.len() as u32).to_le_bytes().to_vec();
    for entry in entries {
        let name: Vec<_> = entry.rel_path.replace('/', "\\").encode_utf16().collect();
        if name.len() >= 260 {
            return None;
        }
        let mut filename = [0; 260];
        filename[..name.len()].copy_from_slice(&name);
        let ticks = entry
            .modified_ms
            .saturating_add(11_644_473_600_000)
            .saturating_mul(10_000);
        let descriptor = FILEDESCRIPTORW {
            dwFlags: (FD_ATTRIBUTES.0
                | FD_FILESIZE.0
                | FD_PROGRESSUI.0
                | FD_WRITESTIME.0
                | FD_UNICODE.0) as u32,
            dwFileAttributes: if entry.is_dir {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            }
            .0,
            nFileSizeHigh: (entry.size >> 32) as u32,
            nFileSizeLow: entry.size as u32,
            ftLastWriteTime: FILETIME {
                dwLowDateTime: ticks as u32,
                dwHighDateTime: (ticks >> 32) as u32,
            },
            cFileName: filename,
            ..Default::default()
        };
        // FILEDESCRIPTORW has byte packing, with no padding between the initialized fields.
        bytes.extend_from_slice(unsafe {
            std::slice::from_raw_parts(
                (&descriptor as *const FILEDESCRIPTORW).cast(),
                size_of::<FILEDESCRIPTORW>(),
            )
        });
    }
    Some(bytes)
}

fn global(bytes: &[u8]) -> Result<STGMEDIUM> {
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            let _ = GlobalFree(Some(handle));
            return Err(E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast(), bytes.len());
        let _ = GlobalUnlock(handle);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: handle },
            ..Default::default()
        })
    }
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct Files {
    promise: Arc<FilePromise>,
    descriptor: u16,
    contents: u16,
    marker: u16,
    exclude_history: u16,
    blob: Option<Vec<u8>>,
    asynchronous: AtomicBool,
    active: AtomicBool,
}

pub(super) fn install(promise: Arc<FilePromise>) -> Result<IDataObject> {
    let object = data_object(promise);
    unsafe { OleSetClipboard(&object)? };
    Ok(object)
}

pub(super) fn clear_if_current(object: IDataObject) {
    // The projected OleIsCurrentClipboard collapses S_FALSE and S_OK into Ok(()).
    #[link(name = "ole32")]
    extern "system" {
        fn OleIsCurrentClipboard(object: *mut c_void) -> HRESULT;
    }
    unsafe {
        if OleIsCurrentClipboard(object.as_raw()) == S_OK {
            let _ = OleSetClipboard(None);
        }
    }
}

fn data_object(promise: Arc<FilePromise>) -> IDataObject {
    Files {
        blob: descriptors(&promise.entries),
        promise,
        descriptor: unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) } as u16,
        contents: unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) } as u16,
        marker: marker() as u16,
        exclude_history: unsafe {
            RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"))
        } as u16,
        asynchronous: AtomicBool::new(true),
        active: AtomicBool::new(false),
    }
    .into()
}

fn catch_hresult(f: impl FnOnce() -> HRESULT) -> HRESULT {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(hr) => hr,
        Err(_) => {
            tracing::error!("panic caught at Windows COM boundary");
            E_UNEXPECTED
        }
    }
}

fn catch_result<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(res) => res,
        Err(_) => {
            tracing::error!("panic caught at Windows COM boundary");
            Err(E_UNEXPECTED.into())
        }
    }
}

impl IDataObject_Impl for Files_Impl {
    fn QueryGetData(&self, fmt: *const FORMATETC) -> HRESULT {
        catch_hresult(|| {
            let Some(fmt) = (unsafe { fmt.as_ref() }) else {
                return E_POINTER;
            };
            if fmt.dwAspect != DVASPECT_CONTENT.0 {
                return DV_E_DVASPECT;
            }
            if self.blob.is_none()
                && (fmt.cfFormat == self.contents || fmt.cfFormat == self.descriptor)
            {
                return DV_E_FORMATETC;
            }
            let medium = if fmt.cfFormat == self.contents {
                if fmt.lindex != -1
                    && !self
                        .promise
                        .entries
                        .get(fmt.lindex as usize)
                        .is_some_and(|e| !e.is_dir)
                {
                    return DV_E_LINDEX;
                }
                TYMED_ISTREAM
            } else if [
                self.descriptor,
                self.marker,
                self.exclude_history,
                super::CF_HDROP as u16,
            ]
            .contains(&fmt.cfFormat)
            {
                TYMED_HGLOBAL
            } else {
                return DV_E_FORMATETC;
            };
            if fmt.tymed & medium.0 as u32 == 0 {
                DV_E_TYMED
            } else {
                S_OK
            }
        })
    }

    fn GetData(&self, fmt: *const FORMATETC) -> Result<STGMEDIUM> {
        catch_result(|| {
            self.QueryGetData(fmt).ok()?;
            let fmt = unsafe { &*fmt };
            if fmt.cfFormat == self.descriptor {
                return global(self.blob.as_deref().ok_or(DV_E_FORMATETC)?);
            }
            if fmt.cfFormat == self.marker || fmt.cfFormat == self.exclude_history {
                return global(&[1]);
            }
            if fmt.cfFormat == super::CF_HDROP as u16 {
                return global(&encode_dropfiles_wide(
                    &self.promise.paths().map_err(paste_error)?,
                ));
            }
            let index = usize::try_from(fmt.lindex).map_err(|_| DV_E_LINDEX)?;
            let size = self
                .promise
                .entries
                .get(index)
                .ok_or(DV_E_LINDEX)?
                .size;
            self.promise.request().map_err(paste_error)?;
            let promise = self.promise.clone();
            let stream: IStream = FileStream {
                size,
                read_at: Arc::new(move |offset, buf| promise.read_at(index, offset, buf)),
                pos: Mutex::new(0),
            }
            .into();
            Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                ..Default::default()
            })
        })
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        catch_result(|| {
            if direction != DATADIR_GET.0 as u32 {
                return Err(E_NOTIMPL.into());
            }
            let formats = [
                (self.descriptor, TYMED_HGLOBAL),
                (self.contents, TYMED_ISTREAM),
                (super::CF_HDROP as u16, TYMED_HGLOBAL),
                (self.marker, TYMED_HGLOBAL),
                (self.exclude_history, TYMED_HGLOBAL),
            ]
            .map(|(cf, medium)| FORMATETC {
                cfFormat: cf,
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: medium.0 as u32,
                ..Default::default()
            });
            // A long relative path cannot fit FILEDESCRIPTORW. Keep CF_HDROP delayed
            // for the whole selection instead of fetching it during publication.
            let first = if self.blob.is_some() { 0 } else { 2 };
            unsafe { SHCreateStdEnumFmtEtc(&formats[first..]) }
        })
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        catch_hresult(|| {
            if !out.is_null() {
                unsafe { std::ptr::addr_of_mut!((*out).ptd).write(std::ptr::null_mut()) };
            }
            E_NOTIMPL
        })
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

fn paste_error(err: anyhow::Error) -> windows::core::Error {
    tracing::debug!(%err, "virtual file paste failed");
    windows::core::Error::new(STG_E_READFAULT, err.to_string())
}

impl IDataObjectAsyncCapability_Impl for Files_Impl {
    fn SetAsyncMode(&self, mode: BOOL) -> Result<()> {
        catch_result(|| {
            self.asynchronous.store(mode.as_bool(), Ordering::Release);
            Ok(())
        })
    }
    fn GetAsyncMode(&self) -> Result<BOOL> {
        catch_result(|| Ok(self.asynchronous.load(Ordering::Acquire).into()))
    }
    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        catch_result(|| {
            self.promise.request().map_err(paste_error)?;
            self.active.store(true, Ordering::Release);
            Ok(())
        })
    }
    fn InOperation(&self) -> Result<BOOL> {
        catch_result(|| Ok(self.active.load(Ordering::Acquire).into()))
    }
    fn EndOperation(&self, result: HRESULT, _: Ref<IBindCtx>, _: u32) -> Result<()> {
        catch_result(|| {
            if result.is_err() {
                self.promise.abort("Explorer cancelled file extraction");
            }
            self.active.store(false, Ordering::Release);
            Ok(())
        })
    }
}

type ReadFile = dyn Fn(u64, &mut [u8]) -> anyhow::Result<usize> + Send + Sync;

#[implement(IStream)]
struct FileStream {
    size: u64,
    read_at: Arc<ReadFile>,
    pos: Mutex<u64>,
}

impl ISequentialStream_Impl for FileStream_Impl {
    fn Read(&self, buf: *mut c_void, count: u32, read: *mut u32) -> HRESULT {
        catch_hresult(|| {
            if !read.is_null() {
                unsafe { *read = 0 };
            }
            if count == 0 {
                return S_OK;
            }
            if buf.is_null() {
                return STG_E_INVALIDPOINTER;
            }
            let buf = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), count as usize) };
            let mut pos = self.pos.lock().unwrap_or_else(|e| e.into_inner());
            let mut done = 0;
            while done < buf.len() {
                match (self.read_at)(*pos, &mut buf[done..]) {
                    Ok(0) => break,
                    Ok(n) => {
                        done += n;
                        *pos += n as u64;
                        if !read.is_null() {
                            unsafe { *read = done as u32 };
                        }
                    }
                    Err(err) => return paste_error(err).code(),
                }
            }
            if done == buf.len() {
                S_OK
            } else {
                S_FALSE
            }
        })
    }
    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for FileStream_Impl {
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, out: *mut u64) -> Result<()> {
        catch_result(|| {
            let mut pos = self.pos.lock().unwrap_or_else(|e| e.into_inner());
            let base = match origin {
                STREAM_SEEK_SET => 0,
                STREAM_SEEK_CUR => *pos,
                STREAM_SEEK_END => self.size,
                _ => return Err(STG_E_INVALIDFUNCTION.into()),
            };
            *pos = base
                .checked_add_signed(offset)
                .ok_or(STG_E_INVALIDFUNCTION)?;
            if !out.is_null() {
                unsafe { *out = *pos };
            }
            Ok(())
        })
    }
    fn Stat(&self, out: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        catch_result(|| {
            if out.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe {
                out.write(STATSTG {
                    r#type: STGTY_STREAM.0 as u32,
                    cbSize: self.size,
                    ..Default::default()
                });
            }
            Ok(())
        })
    }
    fn Clone(&self) -> Result<IStream> {
        catch_result(|| {
            Ok(FileStream {
                size: self.size,
                read_at: self.read_at.clone(),
                pos: Mutex::new(*self.pos.lock().unwrap_or_else(|e| e.into_inner())),
            }
            .into())
        })
    }
    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }
    fn CopyTo(
        &self,
        dest: Ref<IStream>,
        count: u64,
        read: *mut u64,
        written: *mut u64,
    ) -> Result<()> {
        catch_result(|| {
            let dest = dest.as_ref().ok_or(E_POINTER)?;
            let mut buf = vec![0u8; count.min(256 * 1024) as usize];
            let mut copied = 0u64;
            unsafe {
                if !read.is_null() {
                    *read = 0;
                }
                if !written.is_null() {
                    *written = 0;
                }
                while copied < count {
                    let mut got = 0;
                    let want = (count - copied).min(buf.len() as u64) as u32;
                    let result = self.Read(buf.as_mut_ptr().cast(), want, &mut got);
                    if !read.is_null() {
                        *read += u64::from(got);
                    }
                    result.ok()?;
                    if got == 0 {
                        break;
                    }
                    let mut sent = 0;
                    let result = dest.Write(buf.as_ptr().cast(), got, Some(&mut sent));
                    if !written.is_null() {
                        *written += u64::from(sent);
                    }
                    result.ok()?;
                    if sent != got {
                        return Err(STG_E_WRITEFAULT.into());
                    }
                    copied += u64::from(got);
                }
            }
            Ok(())
        })
    }
    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }
    fn Revert(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn group_descriptor_preserves_tree_and_64_bit_lengths() {
        let root = PromisedEntry {
            rel_path: "folder".into(),
            is_dir: true,
            size: 0,
            modified_ms: 0,
        };
        let file = PromisedEntry {
            rel_path: "folder/file".into(),
            is_dir: false,
            size: 1 << 33,
            modified_ms: 7,
        };
        let data = descriptors(&[root, file]).unwrap();
        assert_eq!(&data[..4], &2u32.to_le_bytes());
        let records = data[4..].as_ptr().cast::<FILEDESCRIPTORW>();
        let root = unsafe { records.read_unaligned() };
        let file = unsafe { records.add(1).read_unaligned() };
        let (attr, high, name) = (root.dwFileAttributes, file.nFileSizeHigh, file.cFileName);
        assert_eq!(attr, FILE_ATTRIBUTE_DIRECTORY.0);
        assert_eq!(high, 2);
        assert_eq!(String::from_utf16_lossy(&name[..11]), r"folder\file");
    }
    #[test]
    fn stream_reads_and_seeks_on_a_mock_transfer() {
        let stream: IStream = FileStream {
            size: 6,
            read_at: Arc::new(|offset, buf| {
                let bytes = b"abcdef".get(offset as usize..).unwrap_or_default();
                let n = buf.len().min(bytes.len()).min(2);
                buf[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            }),
            pos: Mutex::new(0),
        }
        .into();
        let mut data = [0u8; 8];
        let mut read = 0;
        unsafe {
            stream.Seek(1, STREAM_SEEK_SET, None).unwrap();
            assert_eq!(
                stream.Read(data.as_mut_ptr().cast(), 8, Some(&mut read)),
                S_FALSE
            );
        }
        assert_eq!(&data[..read as usize], b"bcdef");
    }

    #[test]
    fn read_error_preserves_partial_count_and_cursor() {
        let stream: IStream = FileStream {
            size: 4,
            read_at: Arc::new(|offset, buf| {
                if offset != 0 {
                    anyhow::bail!("cancelled");
                }
                buf[..2].copy_from_slice(b"ab");
                Ok(2)
            }),
            pos: Mutex::new(0),
        }
        .into();
        let mut data = [0; 4];
        let mut read = 0;
        let mut pos = 0;
        unsafe {
            assert_eq!(
                stream.Read(data.as_mut_ptr().cast(), 4, Some(&mut read)),
                STG_E_READFAULT
            );
            stream.Seek(0, STREAM_SEEK_CUR, Some(&mut pos)).unwrap();
        }
        assert_eq!((read, pos), (2, 2));
        assert_eq!(&data[..2], b"ab");
    }

    #[test]
    fn long_tree_advertises_only_delayed_paths_and_markers() {
        let promise = Arc::new(FilePromise::new(
            vec![PromisedEntry {
                rel_path: format!("{}/{}", "a".repeat(140), "b".repeat(140)),
                is_dir: false,
                size: 2 << 30,
                modified_ms: 0,
            }],
            || panic!("format inspection requested file data"),
        ));
        let object = data_object(promise.clone());
        let enumerator = unsafe { object.EnumFormatEtc(DATADIR_GET.0 as u32) }.unwrap();
        let mut formats = [FORMATETC::default(); 5];
        let mut fetched = 0;
        unsafe { enumerator.Next(&mut formats, Some(&mut fetched)) }
            .ok()
            .unwrap();
        assert_eq!(fetched, 3);
        assert_eq!(formats[0].cfFormat, super::super::CF_HDROP as u16);
        assert_eq!(unsafe { object.QueryGetData(&formats[0]) }, S_OK);
        assert!(!promise.requested());
    }

    #[test]
    fn com_callbacks_catch_panics_and_handle_poisoned_locks() {
        // 1. Panic inside read_at must not cross the extern "system" ISequentialStream::Read boundary.
        let panicking_stream: IStream = FileStream {
            size: 16,
            read_at: Arc::new(|_, _| panic!("boom inside read_at")),
            pos: Mutex::new(0),
        }
        .into();
        let mut buf = [0u8; 8];
        let mut read = 0u32;
        let hr = unsafe { panicking_stream.Read(buf.as_mut_ptr().cast(), 8, Some(&mut read)) };
        assert_eq!(hr, E_UNEXPECTED);

        // 2. Poisoned FileStream.pos mutex must not panic in Seek / Read / Clone.
        let fs = FileStream {
            size: 4,
            read_at: Arc::new(|offset, out| {
                let data = b"abcd".get(offset as usize..).unwrap_or_default();
                let n = out.len().min(data.len());
                out[..n].copy_from_slice(&data[..n]);
                Ok(n)
            }),
            pos: Mutex::new(1),
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = fs.pos.lock().unwrap();
            panic!("poison pos mutex");
        }));
        assert!(fs.pos.is_poisoned());
        let stream: IStream = fs.into();
        let mut pos = 0u64;
        unsafe {
            stream.Seek(0, STREAM_SEEK_CUR, Some(&mut pos)).unwrap();
            assert_eq!(pos, 1);
            let cloned = stream.Clone().unwrap();
            let mut cpos = 0u64;
            cloned.Seek(0, STREAM_SEEK_CUR, Some(&mut cpos)).unwrap();
            assert_eq!(cpos, 1);
        }

        // 3. Panic inside FilePromise start callback must be caught at IDataObjectAsyncCapability::StartOperation.
        let panicking_promise = Arc::new(FilePromise::new(
            vec![PromisedEntry {
                rel_path: "a.txt".into(),
                size: 4,
                is_dir: false,
                modified_ms: 0,
            }],
            || panic!("boom inside promise start"),
        ));
        let object = data_object(panicking_promise);
        let async_cap: IDataObjectAsyncCapability = object.cast().unwrap();
        let err = unsafe { async_cap.StartOperation(None) }.unwrap_err();
        assert_eq!(err.code(), E_UNEXPECTED);
    }

    #[test]
    #[ignore = "manual Explorer test; replaces the interactive Windows clipboard"]
    fn manually_paste_virtual_file() {
        use crate::ClipboardBackend;
        let backend = super::super::WindowsClipboard::new();
        backend.start_watch(Box::new(|| {})).unwrap();
        let path = std::env::temp_dir().join(format!("seam-manual-{}.txt", std::process::id()));
        std::fs::write(&path, b"Seam virtual file").unwrap();
        let p = Arc::new(FilePromise::new(
            vec![PromisedEntry {
                rel_path: "Seam.txt".into(),
                size: 17,
                is_dir: false,
                modified_ms: 0,
            }],
            || true,
        ));
        p.complete(vec![path.clone()]).unwrap();
        backend.offer_files(p).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(30));
        backend.stop_watch();
        std::fs::remove_file(path).unwrap();
    }
}
