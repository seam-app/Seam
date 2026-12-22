//! Native Windows clipboard backend using `AddClipboardFormatListener`, `WM_CLIPBOARDUPDATE`,
//! `CF_UNICODETEXT`, `"HTML Format"`, `"PNG"` + `CF_DIB`, and `CF_HDROP`.

mod ole;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, PostMessageW, PostQuitMessage, RegisterClassW, SetWindowLongPtrW,
    TranslateMessage, CREATESTRUCTW, GWLP_USERDATA, HWND_MESSAGE, MSG, WM_APP, WM_CLIPBOARDUPDATE,
    WM_CREATE, WM_DESTROY, WNDCLASSW,
};

use crate::formats::{dib_to_png, encode_dropfiles_wide, format_cf_html, parse_cf_html, png_to_dib};
use crate::{marks, quick_content_fingerprint, ClipboardBackend, ClipboardContent, MarkedContent};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;

/// Custom message posted to our message-only listener window to shut down the watcher cleanly.
const WM_SEAM_STOP: u32 = WM_APP + 1;

/// Sentinel sequence number meaning "no self-write recorded yet".
const WM_SEAM_OFFER: u32 = WM_APP + 2;
const SEQ_NONE: u32 = u32::MAX;

struct WatcherState {
    hwnd: AtomicIsize,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// Shared self-write suppression state synchronized between `write()` and `WM_CLIPBOARDUPDATE`.
struct SuppressState {
    /// Mutex held during `write()` so `WM_CLIPBOARDUPDATE` cannot race before `last_self_seq` and
    /// `last_self_fp` are recorded.
    pending: Mutex<Option<(u32, Arc<crate::FilePromise>)>>,
    write_lock: Mutex<()>,
    last_self_seq: AtomicU32,
    /// Fast BLAKE3 fingerprint of the content Seam last wrote, and whether Seam wrote it with the
    /// private marks. Suppresses secondary `WM_CLIPBOARDUPDATE` notifications emitted when Windows
    /// Clipboard History / Explorer bumps the sequence number after Seam's write without changing
    /// the actual clipboard payload.
    last_self_fp: Mutex<Option<([u8; 32], bool)>>,
}

struct WindowUserData {
    on_change: Box<dyn Fn() + Send + Sync>,
    suppress: Arc<SuppressState>,
    owned: std::cell::Cell<Option<windows::Win32::System::Com::IDataObject>>,
}

/// Native Win32 clipboard implementation.
pub struct WindowsClipboard {
    suppress: Arc<SuppressState>,
    watcher: WatcherState,
}

impl Default for WindowsClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsClipboard {
    pub fn new() -> Self {
        Self {
            suppress: Arc::new(SuppressState {
                pending: Mutex::default(),
                write_lock: Mutex::new(()),
                last_self_seq: AtomicU32::new(SEQ_NONE),
                last_self_fp: Mutex::new(None),
            }),
            watcher: WatcherState {
                hwnd: AtomicIsize::new(0),
                thread: Mutex::new(None),
            },
        }
    }
}

impl Drop for WindowsClipboard {
    fn drop(&mut self) {
        self.stop_watch();
    }
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Result<Self> {
        for attempt in 0..12 {
            // SAFETY: Passing `None` associates clipboard ownership with the current task.
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Self);
            }
            if attempt + 1 < 12 {
                std::thread::sleep(Duration::from_millis(8));
            }
        }
        bail!("OpenClipboard failed after retries (clipboard busy)")
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: Only constructed after a successful `OpenClipboard`.
        let _ = unsafe { CloseClipboard() };
    }
}

fn cf_html_format() -> u32 {
    // SAFETY: Standard Win32 format registration with static UTF-16 literal.
    unsafe { RegisterClipboardFormatW(w!("HTML Format")) }
}

fn cf_png_format() -> u32 {
    // SAFETY: Standard Win32 format registration with static UTF-16 literal.
    unsafe { RegisterClipboardFormatW(w!("PNG")) }
}

fn read_global_bytes(format: u32) -> Option<Vec<u8>> {
    // SAFETY: Caller holds open `ClipboardGuard`.
    let handle = unsafe { GetClipboardData(format) }.ok()?;
    let hglobal = HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(hglobal) };
    if size == 0 {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) }.to_vec();
    let _ = unsafe { GlobalUnlock(hglobal) };
    Some(bytes)
}

fn set_global_bytes(format: u32, data: &[u8]) -> Result<()> {
    // SAFETY: Allocate moveable global memory, copy bytes, unlock, and transfer ownership to the
    // clipboard on success (freeing on failure).
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, data.len())
            .map_err(|e| anyhow!("GlobalAlloc failed: {e}"))?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            bail!("GlobalLock failed");
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
        let _ = GlobalUnlock(hmem);
        if let Err(err) = SetClipboardData(format, Some(HANDLE(hmem.0))) {
            let _ = GlobalFree(Some(hmem));
            bail!("SetClipboardData(format={format}) failed: {err}");
        }
    }
    Ok(())
}

fn read_hdrop_paths() -> Option<Vec<PathBuf>> {
    // SAFETY: Caller holds open `ClipboardGuard`.
    unsafe {
        let handle = GetClipboardData(CF_HDROP).ok()?;
        let hdrop = HDROP(handle.0);
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        if count == 0 {
            return None;
        }
        let mut paths = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let len = DragQueryFileW(hdrop, idx, None);
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let written = DragQueryFileW(hdrop, idx, Some(&mut buf));
            if written > 0 {
                paths.push(PathBuf::from(String::from_utf16_lossy(
                    &buf[..written as usize],
                )));
            }
        }
        if paths.is_empty() {
            None
        } else {
            Some(paths)
        }
    }
}

fn read_unicode_text() -> Option<String> {
    let bytes = read_global_bytes(CF_UNICODETEXT)?;
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0)
        .collect();
    Some(String::from_utf16_lossy(&units))
}

/// Set the private marks on the open, emptied clipboard. They go on before the content, so the
/// content is never there without them: if one cannot be set, the write ends with the clipboard
/// still empty. Caller holds an open [`ClipboardGuard`].
fn set_private_marks(private: bool) -> Result<()> {
    for (name, data) in marks::windows_write_marks(private) {
        let format = unsafe { RegisterClipboardFormatW(&HSTRING::from(*name)) };
        if format == 0 {
            bail!("RegisterClipboardFormatW failed for a private mark");
        }
        set_global_bytes(format, data)?;
    }
    Ok(())
}

/// The content and its mark, read while the clipboard is open, so nobody can change it between.
fn read_windows_clipboard_marked() -> Result<Option<MarkedContent>> {
    let _guard = ClipboardGuard::open()?;
    let Some(content) = read_open_clipboard()? else { return Ok(None) };
    Ok(Some(MarkedContent { content, private: open_clipboard_is_private() }))
}

/// Caller holds an open [`ClipboardGuard`].
fn open_clipboard_is_private() -> bool {
    let format = |name: &str| unsafe { RegisterClipboardFormatW(&HSTRING::from(name)) };
    let present = |format: u32| unsafe { IsClipboardFormatAvailable(format) }.is_ok();
    for name in marks::WINDOWS_PRIVATE_FORMATS {
        let id = format(name);
        if id == 0 || present(id) {
            return true;
        }
    }
    let history = format(marks::WINDOWS_HISTORY_FORMAT);
    history == 0
        || (present(history) && !marks::windows_history_allowed(read_global_bytes(history).as_deref()))
}

/// Caller holds an open [`ClipboardGuard`].
fn read_open_clipboard() -> Result<Option<ClipboardContent>> {
    if unsafe { IsClipboardFormatAvailable(ole::marker()) }.is_ok() {
        return Ok(None);
    }

    // 1. Files (`CF_HDROP`) take highest priority.
    if unsafe { IsClipboardFormatAvailable(CF_HDROP) }.is_ok() {
        if let Some(paths) = read_hdrop_paths() {
            return Ok(Some(ClipboardContent::Files { paths }));
        }
    }

    // 2. Images: prefer native registered `"PNG"`, fall back to `CF_DIBV5` / `CF_DIB`.
    let png_fmt = cf_png_format();
    if png_fmt != 0 && unsafe { IsClipboardFormatAvailable(png_fmt) }.is_ok() {
        if let Some(png) = read_global_bytes(png_fmt) {
            if !png.is_empty() {
                return Ok(Some(ClipboardContent::Image { png }));
            }
        }
    }
    for dib_fmt in [CF_DIBV5, CF_DIB] {
        if unsafe { IsClipboardFormatAvailable(dib_fmt) }.is_ok() {
            if let Some(dib) = read_global_bytes(dib_fmt) {
                match dib_to_png(&dib) {
                    Ok(png) => return Ok(Some(ClipboardContent::Image { png })),
                    Err(err) => {
                        tracing::debug!(error = %err, format = dib_fmt, "failed to convert DIB to PNG");
                    }
                }
            }
        }
    }

    // 3. Text & optional HTML (`CF_UNICODETEXT` + `"HTML Format"`).
    let html_fmt = cf_html_format();
    let html = if html_fmt != 0 && unsafe { IsClipboardFormatAvailable(html_fmt) }.is_ok() {
        read_global_bytes(html_fmt).and_then(|b| parse_cf_html(&b))
    } else {
        None
    };
    let plain = if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_ok() {
        read_unicode_text()
    } else {
        None
    };

    match (plain, html) {
        (Some(p), h) => Ok(Some(ClipboardContent::Text { plain: p, html: h })),
        (None, Some(h)) => Ok(Some(ClipboardContent::Text {
            plain: String::new(),
            html: Some(h),
        })),
        (None, None) => Ok(None),
    }
}

impl ClipboardBackend for WindowsClipboard {
    fn read_marked(&self) -> Result<Option<MarkedContent>> {
        read_windows_clipboard_marked()
    }

    fn write_marked(&self, content: &ClipboardContent, private: bool) -> Result<()> {
        let _write_lock = self
            .suppress
            .write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        {
            let _guard = ClipboardGuard::open()?;
            // SAFETY: Clipboard is open via `ClipboardGuard`.
            unsafe { EmptyClipboard() }.map_err(|e| anyhow!("EmptyClipboard failed: {e}"))?;
            set_private_marks(private)?;

            match content {
                ClipboardContent::Text { plain, html } => {
                    let mut utf16 = Vec::with_capacity((plain.len() + 1) * 2);
                    for u in plain.encode_utf16() {
                        utf16.extend_from_slice(&u.to_le_bytes());
                    }
                    utf16.extend_from_slice(&0u16.to_le_bytes());
                    set_global_bytes(CF_UNICODETEXT, &utf16)?;

                    if let Some(html_str) = html {
                        let html_fmt = cf_html_format();
                        if html_fmt != 0 {
                            let mut cf_html = format_cf_html(html_str);
                            cf_html.push(0);
                            set_global_bytes(html_fmt, &cf_html)?;
                        }
                    }
                }
                ClipboardContent::Image { png } => {
                    let png_fmt = cf_png_format();
                    if png_fmt != 0 {
                        set_global_bytes(png_fmt, png)?;
                    }
                    match png_to_dib(png) {
                        Ok(dib) => {
                            if let Err(err) = set_global_bytes(CF_DIB, &dib) {
                                tracing::debug!(error = %err, "failed to also set CF_DIB alongside PNG");
                            }
                        }
                        Err(err) => {
                            tracing::debug!(error = %err, "failed to encode PNG to CF_DIB");
                        }
                    }
                }
                ClipboardContent::Files { paths } => {
                    let drop_bytes = encode_dropfiles_wide(paths);
                    set_global_bytes(CF_HDROP, &drop_bytes)?;
                }
            }
        }

        // Record BOTH the sequence number and the content fingerprint immediately after
        // `CloseClipboard()` while still holding `write_lock`, so both direct `WM_CLIPBOARDUPDATE`
        // notifications AND secondary bumps from Windows Clipboard History / Explorer are ignored.
        let seq = unsafe { GetClipboardSequenceNumber() };
        self.suppress.last_self_seq.store(seq, Ordering::Release);
        *self
            .suppress
            .last_self_fp
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((quick_content_fingerprint(content), private));
        Ok(())
    }

    fn offer_files(&self, promise: Arc<crate::FilePromise>) -> Result<()> {
        let hwnd = self.watcher.hwnd.load(Ordering::Acquire);
        if hwnd == 0 {
            bail!("clipboard STA unavailable");
        }
        let sequence = unsafe { GetClipboardSequenceNumber() };
        *self.suppress.pending.lock().unwrap() = Some((sequence, promise));
        unsafe {
            PostMessageW(
                Some(HWND(hwnd as *mut c_void)),
                WM_SEAM_OFFER,
                WPARAM(0),
                LPARAM(0),
            )?;
        }
        Ok(())
    }

    fn start_watch(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Result<()> {
        self.stop_watch();

        let suppress = Arc::clone(&self.suppress);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<isize>>(1);

        let handle = std::thread::Builder::new()
            .name("seam-clipboard-win".into())
            .spawn(move || {
                // The existing listener is a dedicated STA with a Win32 message pump.
                let user_data = Box::new(WindowUserData {
                    on_change,
                    suppress,
                    owned: Default::default(),
                });
                let user_ptr = Box::into_raw(user_data);

                let hwnd = match create_listener_window(user_ptr) {
                    Ok(h) => h,
                    Err(err) => {
                        // SAFETY: Window creation failed; reclaim `user_ptr`.
                        unsafe {
                            drop(Box::from_raw(user_ptr));
                        }
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                if let Err(err) = unsafe { AddClipboardFormatListener(hwnd) } {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                        drop(Box::from_raw(user_ptr));
                    }
                    let _ = ready_tx.send(Err(anyhow!("AddClipboardFormatListener failed: {err}")));
                    return;
                }

                let ole = unsafe { windows::Win32::System::Ole::OleInitialize(None) }.is_ok();
                let _ = ready_tx.send(Ok(hwnd.0 as isize));

                let mut msg = MSG::default();
                // SAFETY: Standard Win32 message loop for our thread-owned message-only window.
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                unsafe {
                    if let Some(object) = (*user_ptr).owned.take() {
                        ole::clear_if_current(object);
                    }
                    let _ = RemoveClipboardFormatListener(hwnd);
                    let _ = DestroyWindow(hwnd);
                    drop(Box::from_raw(user_ptr));
                    if ole {
                        windows::Win32::System::Ole::OleUninitialize();
                    }
                }
            })?;

        match ready_rx.recv() {
            Ok(Ok(hwnd_raw)) => {
                self.watcher.hwnd.store(hwnd_raw, Ordering::Release);
                *self.watcher.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
                Ok(())
            }
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                bail!("Windows clipboard watcher thread exited before startup")
            }
        }
    }

    fn stop_watch(&self) {
        let hwnd_raw = self.watcher.hwnd.swap(0, Ordering::AcqRel);
        if hwnd_raw != 0 {
            let hwnd = HWND(hwnd_raw as *mut c_void);
            // SAFETY: Posting `WM_SEAM_STOP` asks our listener window to remove the clipboard
            // format listener and destroy itself, which triggers `WM_DESTROY` -> `PostQuitMessage`.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_SEAM_STOP, WPARAM(0), LPARAM(0)) };
        }
        if let Some(handle) = self
            .watcher
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

fn create_listener_window(user_ptr: *mut WindowUserData) -> Result<HWND> {
    let class_name = w!("SeamClipboardListenerWindow");
    unsafe {
        let hinstance = GetModuleHandleW(PCWSTR::null())
            .map_err(|e| anyhow!("GetModuleHandleW failed: {e}"))?;

        let wc = WNDCLASSW {
            lpfnWndProc: Some(clipboard_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        // Registration may return 0 if already registered in this process; that is fine.
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            Default::default(),
            class_name,
            w!("SeamClipboardListener"),
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            Some(user_ptr as *const c_void),
        )
        .map_err(|e| anyhow!("CreateWindowExW failed: {e}"))?;

        Ok(hwnd)
    }
}

unsafe extern "system" fn clipboard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            LRESULT(0)
        }
        WM_SEAM_OFFER => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowUserData;
            if let Some(data) = ptr.as_ref() {
                let pending = data.suppress.pending.lock().unwrap().take();
                if let Some((sequence, promise)) = pending.filter(|(_, p)| !p.failed()) {
                    if sequence != GetClipboardSequenceNumber() {
                        promise.abort("Clipboard changed before the file offer could be installed");
                        return LRESULT(0);
                    }
                    match ole::install(promise.clone()) {
                        Ok(object) => data.owned.set(Some(object)),
                        Err(err) => {
                            tracing::warn!(%err, "OLE file promise unavailable; fetching real paths");
                            promise.use_eager_fallback();
                            let _ = promise.request();
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowUserData;
            if !ptr.is_null() {
                let data = &*ptr;
                let (seq_matched, expected_fp) = {
                    let _lock = data
                        .suppress
                        .write_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let cur_seq = GetClipboardSequenceNumber();
                    let self_seq = data.suppress.last_self_seq.load(Ordering::Acquire);
                    let matched = self_seq != SEQ_NONE && cur_seq == self_seq;
                    let fp = *data
                        .suppress
                        .last_self_fp
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    (matched, fp)
                };
                if !seq_matched {
                    let fp_matched = if let Some(expected) = expected_fp {
                        match read_windows_clipboard_marked() {
                            // The same content with another mark than Seam wrote is a new copy.
                            Ok(Some(ref current))
                                if current.private == expected.1
                                    && quick_content_fingerprint(&current.content) == expected.0 =>
                            {
                                let _lock = data
                                    .suppress
                                    .write_lock
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                let fp_slot = data
                                    .suppress
                                    .last_self_fp
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if *fp_slot == Some(expected) {
                                    let cur_seq = GetClipboardSequenceNumber();
                                    data.suppress.last_self_seq.store(cur_seq, Ordering::Release);
                                }
                                true
                            }
                            Ok(_) => {
                                let _lock = data
                                    .suppress
                                    .write_lock
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                let mut fp_slot = data
                                    .suppress
                                    .last_self_fp
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if *fp_slot == Some(expected) {
                                    *fp_slot = None;
                                }
                                false
                            }
                            Err(_) => false,
                        }
                    } else {
                        false
                    };
                    if !fp_matched {
                        (data.on_change)();
                    }
                }
            }
            LRESULT(0)
        }
        WM_SEAM_STOP => {
            let _ = RemoveClipboardFormatListener(hwnd);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Non-destructive lifecycle test verifying `AddClipboardFormatListener` window creation and
    /// clean `WM_SEAM_STOP` shutdown without reading or writing the owner's real clipboard.
    #[test]
    fn windows_clipboard_watcher_start_stop_lifecycle_without_touching_clipboard() {
        let cb = WindowsClipboard::new();
        cb.start_watch(Box::new(|| {})).unwrap();
        // Starting twice cleanly replaces the previous watcher thread.
        cb.start_watch(Box::new(|| {})).unwrap();
        cb.stop_watch();
        // Stopping again is idempotent.
        cb.stop_watch();
    }

    /// The private marks are registered formats. Registering a name only asks the system for
    /// its number: the clipboard is neither opened nor read nor written.
    #[test]
    fn every_private_mark_is_a_format_the_system_registers_and_ordinary_content_has_none() {
        assert!(marks::windows_write_marks(false).is_empty());
        let mut seen = std::collections::HashSet::new();
        for (name, data) in marks::windows_write_marks(true) {
            let format = unsafe { RegisterClipboardFormatW(&HSTRING::from(*name)) };
            assert!((0xC000..=0xFFFF).contains(&format), "{name}: {format:#x}");
            assert!(seen.insert(format), "{name} twice");
            assert_eq!(data.len(), 4, "{name} is a DWORD");
            // The reader asks for the same names, so they resolve to the same numbers.
            assert_eq!(format, unsafe { RegisterClipboardFormatW(&HSTRING::from(*name)) });
        }
        assert_eq!(seen.len(), 4);
        for format in [CF_UNICODETEXT, CF_DIB, CF_HDROP, cf_html_format(), cf_png_format()] {
            assert!(!seen.contains(&format), "a mark must not replace content");
        }
    }

    /// Manual test exercising the REAL Windows clipboard (text + HTML + PNG/DIB + CF_HDROP).
    /// Ignored in automated runs so we never overwrite the owner's real clipboard!
    #[test]
    #[ignore]
    fn windows_real_clipboard_roundtrip_manual() {
        let cb = WindowsClipboard::new();
        let original = cb.read().ok().flatten();

        let text = ClipboardContent::Text {
            plain: "Seam manual test".into(),
            html: Some("<b>Seam</b> manual test".into()),
        };
        cb.write(&text).unwrap();
        assert_eq!(cb.read().unwrap(), Some(text.clone()));
        assert!(!cb.read_marked().unwrap().unwrap().private);

        // With the marks: the same content, read back as private.
        cb.write_marked(&text, true).unwrap();
        let read = cb.read_marked().unwrap().unwrap();
        assert_eq!(read.content, text);
        assert!(read.private);

        if let Some(orig) = original {
            let _ = cb.write(&orig);
        }
    }
}
