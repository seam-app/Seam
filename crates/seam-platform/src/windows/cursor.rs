//! Process-bound cursor hiding and guaranteed restoration for Windows grab mode.
//!
//! Instead of mutating global system cursors via `SetSystemCursor` (which would outlive a hard
//! process kill / End Task), grab mode hides the cursor using a dedicated UI thread owning a
//! small (64×64) topmost layered window (`WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE |
//! WS_EX_TOPMOST`, `LWA_ALPHA = 1`) centered on the park point. Its window class has a `NULL`
//! cursor and its `WM_SETCURSOR` handler sets a `NULL` cursor and returns `TRUE`.
//!
//! During grab mode, `WH_MOUSE_LL` suppresses all mouse moves so the OS cursor remains parked at
//! the center of this shield window without calling `ClipCursor` (avoiding `ClipCursor` clamping
//! on fast flicks and ensuring a stalled hook can never trap the user in a 1×1 clip rect). If the
//! process terminates abruptly, Windows automatically destroys the shield window and the cursor is
//! immediately visible and free.
//!
//! All window creation/positioning/show/hide calls run on the dedicated `seam-cursor-shield`
//! thread—never on the low-level hook thread—so crossings cannot stall system input or trigger
//! `LowLevelHooksTimeout`.
//!
//! [`heal_cursor`] is retained at startup as a backstop (`ClipCursor(None)` + `SPI_SETCURSORS`)
//! in case an older version or external app left blank system cursors or a stale clip behind.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering};
use std::sync::{mpsc, Arc, Once};
use std::thread::{self, JoinHandle};

use windows::core::{w, BOOL, PCWSTR};
#[cfg(test)]
use windows::Win32::Foundation::RECT;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH, HBRUSH};
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
    CTRL_SHUTDOWN_EVENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    ClipCursor, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, PostMessageW, PostQuitMessage, RegisterClassW, SetCursor,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW,
    TranslateMessage, GWLP_USERDATA, HCURSOR, HTCLIENT, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE,
    MSG, SPI_SETCURSORS, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_SHOWWINDOW, SW_HIDE,
    SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_MOUSEACTIVATE, WM_NCHITTEST, WM_SETCURSOR, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

/// Edge length (physical pixels) of the cursor-hiding layered shield window.
pub(crate) const SHIELD_SIZE: i32 = 64;

const SHIELD_CLASS_NAME: PCWSTR = w!("SeamCursorShieldWindow");

/// Re-sync shield window position and visibility with [`ShieldShared`].
const WM_SHIELD_SYNC: u32 = WM_APP + 1;
/// Unconditionally hide the shield window (posted from panic/`atexit`/Ctrl-C guards).
const WM_SHIELD_FORCE_HIDE: u32 = WM_APP + 2;

static REGISTER_SHIELD_CLASS: Once = Once::new();
static SAFETY_HANDLERS_INSTALLED: Once = Once::new();
static CURSOR_CLIPPED: AtomicBool = AtomicBool::new(false);
/// Raw `HWND` of the most recently created active cursor shield window, used only by lock-free
/// emergency restoration handlers (`panic` / `atexit` / `SetConsoleCtrlHandler`).
static ACTIVE_SHIELD_HWND: AtomicIsize = AtomicIsize::new(0);

extern "C" {
    fn atexit(cb: extern "C" fn()) -> i32;
}

extern "C" fn atexit_restore() {
    emergency_restore_cursor_and_clip();
    super::set_high_timer_resolution(false);
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    if matches!(
        ctrl_type,
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        emergency_restore_cursor_and_clip();
    }
    // Return FALSE so default / subsequent handlers still terminate the process normally.
    BOOL(0)
}

/// Install process-wide panic, `atexit`, and console-control restoration guards once.
fn ensure_safety_handlers() {
    SAFETY_HANDLERS_INSTALLED.call_once(|| {
        // 1. Panic hook (chaining onto the previous panic hook).
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            emergency_restore_cursor_and_clip();
            prev_hook(info);
        }));

        // 2. CRT `atexit` handler for normal process exit.
        // SAFETY: `atexit_restore` is an `extern "C"` function that performs only atomic flags
        // and direct Win32 calls (no panics, no Rust mutexes).
        unsafe {
            let _ = atexit(atexit_restore);
        }

        // 3. Console control handler (Ctrl-C, Ctrl-Break, window close, logoff, shutdown).
        // SAFETY: `console_ctrl_handler` has the required `PHANDLER_ROUTINE` signature and is
        // lock-free.
        let _ = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) };
    });
}

/// Compute the top-left physical coordinates for the 64×64 shield window centered on `park_pt`.
#[inline]
pub(crate) fn shield_origin_for_park(park_pt: POINT) -> (i32, i32) {
    (
        park_pt.x.saturating_sub(SHIELD_SIZE / 2),
        park_pt.y.saturating_sub(SHIELD_SIZE / 2),
    )
}

/// Lock-free desired state shared between callers (`WindowsCapture`, capture hook thread) and the
/// dedicated `seam-cursor-shield` UI thread.
struct ShieldShared {
    want_visible: AtomicBool,
    target_x: AtomicI32,
    target_y: AtomicI32,
    hwnd_raw: AtomicIsize,
}

impl ShieldShared {
    fn new() -> Self {
        Self {
            want_visible: AtomicBool::new(false),
            target_x: AtomicI32::new(0),
            target_y: AtomicI32::new(0),
            hwnd_raw: AtomicIsize::new(0),
        }
    }
}

/// Cheap, cloneable, lock-free handle for posting show/hide requests to the cursor shield thread.
///
/// Safe to call from any thread (including inside low-level hook callbacks and `set_grab`): never
/// blocks, never allocates, and never acquires a mutex.
#[derive(Clone)]
pub(crate) struct CursorShieldHandle {
    shared: Arc<ShieldShared>,
}

impl CursorShieldHandle {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new(ShieldShared::new()),
        }
    }

    /// Request the shield UI thread to position the 64×64 shield centered on `park_pt` and show
    /// it without activation (`SW_SHOWNOACTIVATE`). Non-blocking (`PostMessageW`).
    #[inline]
    pub(crate) fn show_at(&self, park_pt: POINT) {
        self.shared.target_x.store(park_pt.x, Ordering::Relaxed);
        self.shared.target_y.store(park_pt.y, Ordering::Relaxed);
        self.shared.want_visible.store(true, Ordering::Release);
        self.post_sync();
    }

    /// Request the shield UI thread to hide the shield window (`SW_HIDE`). Non-blocking.
    #[inline]
    pub(crate) fn hide(&self) {
        self.shared.want_visible.store(false, Ordering::Release);
        self.post_sync();
    }

    #[inline]
    fn post_sync(&self) {
        let raw = self.shared.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut c_void);
            // SAFETY: `PostMessageW` is thread-safe and asynchronous; if the window was just
            // destroyed concurrently, Win32 cleanly returns an error which we ignore.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_SHIELD_SYNC, WPARAM(0), LPARAM(0)) };
        }
    }
}

/// Sync the shield window's position, Z-order, and visibility on its owning UI thread.
fn apply_shield_sync(hwnd: HWND, shared: &ShieldShared) {
    if shared.want_visible.load(Ordering::Acquire) {
        let park_pt = POINT {
            x: shared.target_x.load(Ordering::Relaxed),
            y: shared.target_y.load(Ordering::Relaxed),
        };
        let (left, top) = shield_origin_for_park(park_pt);
        // SAFETY: `hwnd` is our valid shield window owned by this thread.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                left,
                top,
                SHIELD_SIZE,
                SHIELD_SIZE,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        // Re-check in case `hide()` raced while `SetWindowPos`/`ShowWindow` was executing.
        if !shared.want_visible.load(Ordering::Acquire) {
            // SAFETY: `hwnd` is our valid shield window owned by this thread.
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
        }
    } else {
        // SAFETY: `hwnd` is our valid shield window owned by this thread.
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
}

unsafe extern "system" fn shield_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            // Setting a NULL cursor hides the pointer whenever it hovers over the shield window;
            // returning TRUE (1) prevents `DefWindowProcW` from restoring a class/default cursor.
            // SAFETY: `SetCursor(None)` removes the cursor image for this window's thread.
            unsafe {
                SetCursor(None);
            }
            LRESULT(1)
        }
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SHIELD_SYNC => {
            // SAFETY: `GWLP_USERDATA` stores a valid `Arc<ShieldShared>` pointer until `WM_DESTROY`.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const ShieldShared;
            if !ptr.is_null() {
                let shared = unsafe { &*ptr };
                apply_shield_sync(hwnd, shared);
            }
            LRESULT(0)
        }
        WM_SHIELD_FORCE_HIDE => {
            // SAFETY: `GWLP_USERDATA` stores a valid `Arc<ShieldShared>` pointer until `WM_DESTROY`.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const ShieldShared;
            if !ptr.is_null() {
                let shared = unsafe { &*ptr };
                shared.want_visible.store(false, Ordering::Release);
            }
            // SAFETY: `hwnd` is our valid shield window owned by this thread.
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: `hwnd` is our valid shield window owned by this thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            let hwnd_val = hwnd.0 as isize;
            let _ = ACTIVE_SHIELD_HWND.compare_exchange(
                hwnd_val,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            // SAFETY: Reclaim the `Arc<ShieldShared>` stored in `GWLP_USERDATA` and clear slot.
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *const ShieldShared;
            if !ptr.is_null() {
                let shared = unsafe { Arc::from_raw(ptr) };
                let _ = shared.hwnd_raw.compare_exchange(
                    hwnd_val,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                drop(shared);
            }
            // SAFETY: Terminates the shield UI thread's `GetMessageW` pump.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            // SAFETY: Standard Win32 default message processing.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// Dedicated UI thread owning the process-bound cursor-hiding layered window.
pub(crate) struct CursorShield {
    handle: CursorShieldHandle,
    thread: Option<JoinHandle<()>>,
}

impl CursorShield {
    /// Spawn the dedicated cursor shield UI thread bound to `handle`.
    ///
    /// The window is created **hidden** and does not touch or move the OS cursor until
    /// [`CursorShieldHandle::show_at`] is invoked.
    pub(crate) fn start(handle: CursorShieldHandle) -> Option<Self> {
        ensure_safety_handlers();

        let (ready_tx, ready_rx) = mpsc::sync_channel::<bool>(1);
        let shared = Arc::clone(&handle.shared);

        let thread = thread::Builder::new()
            .name("seam-cursor-shield".into())
            .spawn(move || run_shield_thread(shared, ready_tx))
            .ok()?;

        match ready_rx.recv() {
            Ok(true) => Some(Self {
                handle,
                thread: Some(thread),
            }),
            _ => {
                let _ = thread.join();
                None
            }
        }
    }

    /// Hide and destroy the cursor shield window and join its dedicated UI thread.
    pub(crate) fn stop(&mut self) {
        self.handle.hide();
        let raw = self.handle.shared.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut c_void);
            // SAFETY: Posting `WM_CLOSE` triggers `DestroyWindow` + `PostQuitMessage` on the
            // owning shield thread.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for CursorShield {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_shield_thread(shared: Arc<ShieldShared>, ready_tx: mpsc::SyncSender<bool>) {
    // SAFETY: `GetModuleHandleW(None)` returns the current executable module handle.
    let hinstance = unsafe { GetModuleHandleW(None) }.ok();

    REGISTER_SHIELD_CLASS.call_once(|| {
        // SAFETY: `GetStockObject(BLACK_BRUSH)` returns a static system stock GDI brush.
        let bg = unsafe { HBRUSH(GetStockObject(BLACK_BRUSH).0) };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(shield_wnd_proc),
            hInstance: hinstance.map(Into::into).unwrap_or_default(),
            hCursor: HCURSOR::default(), // NULL cursor: `WM_SETCURSOR` keeps it invisible.
            hbrBackground: bg,
            lpszClassName: SHIELD_CLASS_NAME,
            ..Default::default()
        };
        // SAFETY: `wc` uses a static class name and valid window procedure pointer.
        unsafe {
            RegisterClassW(&wc);
        }
    });

    // Note: Intentionally omit `WS_EX_TRANSPARENT` so Windows hit-tests this window and sends
    // `WM_SETCURSOR` to it; alpha 1 (out of 255) is visually invisible while remaining hit-testable.
    // SAFETY: Valid registered class name and Win32 styles; window starts hidden (no `WS_VISIBLE`).
    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            SHIELD_CLASS_NAME,
            w!("SeamCursorShield"),
            WS_POPUP,
            0,
            0,
            SHIELD_SIZE,
            SHIELD_SIZE,
            None,
            None,
            hinstance.map(Into::into),
            None,
        )
    } {
        Ok(h) => h,
        Err(err) => {
            tracing::error!(error = %err, "Failed to create cursor shield window");
            let _ = ready_tx.send(false);
            return;
        }
    };

    // SAFETY: `hwnd` was created with `WS_EX_LAYERED`; alpha 1 makes it visually invisible while
    // keeping pointer hit-testing active.
    if let Err(err) = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA) } {
        tracing::warn!(error = %err, "SetLayeredWindowAttributes failed on cursor shield window");
    }

    let raw_shared = Arc::into_raw(Arc::clone(&shared));
    // SAFETY: `hwnd` is owned by this thread; `WM_DESTROY` reclaims `raw_shared`.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_shared as isize);
    }

    let hwnd_val = hwnd.0 as isize;
    shared.hwnd_raw.store(hwnd_val, Ordering::Release);
    ACTIVE_SHIELD_HWND.store(hwnd_val, Ordering::Release);

    let _ = ready_tx.send(true);

    // Apply immediately if `show_at()` was requested before startup finished.
    if shared.want_visible.load(Ordering::Acquire) {
        apply_shield_sync(hwnd, &shared);
    }

    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message pump for this dedicated shield UI thread.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Defensive cleanup in case the loop exited without `WM_DESTROY`.
    let _ = shared
        .hwnd_raw
        .compare_exchange(hwnd_val, 0, Ordering::AcqRel, Ordering::Acquire);
    let _ = ACTIVE_SHIELD_HWND.compare_exchange(hwnd_val, 0, Ordering::AcqRel, Ordering::Acquire);
}

/// Confine the cursor to a 1×1 physical pixel rectangle anchored at `pt`.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn clip_cursor_at(pt: POINT) {
    ensure_safety_handlers();

    let rect = RECT {
        left: pt.x,
        top: pt.y,
        right: pt.x + 1,
        bottom: pt.y + 1,
    };
    CURSOR_CLIPPED.store(true, Ordering::Release);
    // SAFETY: `rect` is a valid non-empty 1×1 `RECT` on the stack.
    let _ = unsafe { ClipCursor(Some(&rect)) };
}

/// Remove any cursor confinement rectangle. Idempotent.
pub(crate) fn unclip_cursor() {
    if !CURSOR_CLIPPED.swap(false, Ordering::AcqRel) {
        return;
    }
    // SAFETY: Passing `None` releases cursor clipping.
    let _ = unsafe { ClipCursor(None) };
}

/// Lock-free, allocation-free emergency restoration safe for panic hooks, `atexit`, and Ctrl-C.
pub(crate) fn emergency_restore_cursor_and_clip() {
    unclip_cursor();
    let raw = ACTIVE_SHIELD_HWND.load(Ordering::Acquire);
    if raw != 0 {
        let hwnd = HWND(raw as *mut c_void);
        // SAFETY: `PostMessageW` is lock-free and thread-safe; Win32 ignores invalid HWNDs.
        let _ = unsafe { PostMessageW(Some(hwnd), WM_SHIELD_FORCE_HIDE, WPARAM(0), LPARAM(0)) };
    }
}

/// Unconditionally restore system cursors and clear any cursor clip rectangle at process startup.
///
/// Retained as a startup backstop (`ClipCursor(None)` + `SPI_SETCURSORS`) in case an older version
/// of Seam (which used `SetSystemCursor`) left blank system cursors behind.
pub(crate) fn heal_cursor() {
    CURSOR_CLIPPED.store(false, Ordering::Release);
    // SAFETY: Passing `None` releases any active cursor confinement rectangle.
    let _ = unsafe { ClipCursor(None) };
    // SAFETY: `SPI_SETCURSORS` reloads system cursors with uiParam=0, pvParam=NULL, fWinIni=0.
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_SETCURSORS,
            0,
            None,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shield_origin_centers_64x64_on_park_point() {
        assert_eq!(shield_origin_for_park(POINT { x: 960, y: 540 }), (928, 508));
        assert_eq!(shield_origin_for_park(POINT { x: 0, y: 0 }), (-32, -32));
        assert_eq!(
            shield_origin_for_park(POINT { x: -960, y: -540 }),
            (-992, -572)
        );
    }

    #[test]
    fn cursor_shield_starts_hidden_and_stops_cleanly_without_touching_cursor() {
        let handle = CursorShieldHandle::new();
        let mut shield = CursorShield::start(handle.clone()).expect("shield window starts");
        assert_ne!(handle.shared.hwnd_raw.load(Ordering::Acquire), 0);
        assert!(!handle.shared.want_visible.load(Ordering::Acquire));

        shield.stop();
        assert_eq!(handle.shared.hwnd_raw.load(Ordering::Acquire), 0);
    }
}
