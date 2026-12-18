//! Pointer overlay: draws the cursor on a Windows computer that has no pointing device.
//!
//! Windows does not draw the pointer when no mouse is attached, and injected `SendInput` motion
//! does not bring it back: the cursor moves, hover and clicks work, but nothing is painted. While
//! this computer holds the Space cursor ([`crate::Inject::set_pointer_overlay_armed`]) a dedicated
//! `seam-pointer-overlay` thread watches the OS cursor state and, only when the OS itself is not
//! drawing the pointer for that reason, paints the current cursor image in a small topmost
//! layered window that follows the cursor.
//!
//! Safety properties:
//! - No system setting is touched (no Mouse Keys, no `ShowCursor`, no system cursor change). The
//!   window belongs to this process, so Windows removes it when the process ends for any reason.
//! - The window is `WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE`: hit-testing passes
//!   through it, so it cannot take clicks, focus or `WM_SETCURSOR`.
//! - Nothing runs on the hook or inject threads. Arming is one atomic store and one posted
//!   message; the thread sleeps without a timeout while disarmed.
//!
//! The decision logic ([`OverlayLogic`]) and the image conversion ([`compose_premultiplied`]) are
//! pure and unit-tested. The Win32 window and drawing code below them is only type-checked and
//! needs a hardware check on a computer without a mouse.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{s, w, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};

use crate::PointerOverlayEvent;
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXCLUDED_FROM_PEEK,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetObjectW,
    SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, DrawIconEx, GetCursorInfo,
    GetIconInfo, GetSystemMetrics, GetWindow, GetWindowRect, IsWindow, IsWindowVisible, LoadCursorW,
    MsgWaitForMultipleObjectsEx, PeekMessageW, PostThreadMessageW, RegisterClassW, SetWindowPos,
    ShowWindow, UpdateLayeredWindow, CURSORINFO, CURSOR_SHOWING, CURSOR_SUPPRESSED, DI_NORMAL,
    GW_HWNDPREV, HCURSOR, HICON, HTTRANSPARENT, HWND_TOPMOST, ICONINFO, IDC_ARROW, MSG,
    MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, SM_MOUSEPRESENT, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_APP,
    WM_CLOSE, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_DWMCOMPOSITIONCHANGED, WM_NCHITTEST,
    WM_POWERBROADCAST, WM_QUIT, WM_SETTINGCHANGE, WM_THEMECHANGED, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

// ---------------------------------------------------------------------------
// Pure decision logic
// ---------------------------------------------------------------------------

/// How long the fallback arrow stays after the last motion when the OS reports no cursor image
/// (an application may have hidden the pointer on purpose, for example a video player).
const NO_IMAGE_LINGER: Duration = Duration::from_secs(3);
/// Poll period while the overlay is drawn and the pointer moved recently.
const WAIT_DRAWING: Duration = Duration::from_millis(4);
/// Poll period while the overlay is drawn but the pointer has been still.
const WAIT_DRAWING_IDLE: Duration = Duration::from_millis(33);
/// The pointer counts as moving for this long after the last position change.
const MOVING_WINDOW: Duration = Duration::from_millis(500);
/// Poll period while armed but the OS draws its own pointer (watching for an unplugged mouse).
const WAIT_ARMED: Duration = Duration::from_millis(500);
/// Largest cursor edge (physical pixels) the overlay will draw.
const MAX_CURSOR_EDGE: i32 = 256;

/// `SEAM_CURSOR_OVERLAY` override for diagnosing hardware that reports its state differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayMode {
    /// Draw only when the OS hides the pointer because no pointing device is present.
    Auto,
    /// Never draw (`SEAM_CURSOR_OVERLAY=off`).
    Off,
    /// Draw whenever the OS is not drawing the pointer (`SEAM_CURSOR_OVERLAY=force`).
    Force,
}

impl OverlayMode {
    pub(crate) fn parse(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("off" | "0") => Self::Off,
            Some("force") => Self::Force,
            _ => Self::Auto,
        }
    }

    fn from_env() -> Self {
        Self::parse(std::env::var("SEAM_CURSOR_OVERLAY").ok().as_deref())
    }
}

/// One reading of the OS cursor state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CursorSample {
    /// `CURSOR_SHOWING`: the OS is drawing the pointer itself.
    pub showing: bool,
    /// `CURSOR_SUPPRESSED`: the OS withholds the pointer because of the input device in use.
    pub suppressed: bool,
    /// `GetSystemMetrics(SM_MOUSEPRESENT) != 0`.
    pub mouse_present: bool,
    /// Raw `HCURSOR` of the current cursor image, `0` when the OS reports none.
    pub cursor: isize,
    /// Cursor position in physical virtual-desktop pixels.
    pub x: i32,
    pub y: i32,
}

/// What the overlay window should do after a reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Draw {
    Hidden,
    /// Draw `cursor` (`0` = fallback arrow) with its hot spot at `(x, y)`.
    At { x: i32, y: i32, cursor: isize },
}

/// `true` when the OS is not drawing the pointer for a reason Seam should compensate for.
///
/// A pointer hidden by an application on a computer that has a mouse (`showing == false`, not
/// mouse present, suppressed after touch or pen input or not) is left alone.
pub(crate) fn os_withholds_pointer(mode: OverlayMode, s: &CursorSample) -> bool {
    match mode {
        OverlayMode::Off => false,
        OverlayMode::Force => !s.showing,
        // `CURSOR_SUPPRESSED` is Windows hiding the pointer on purpose after touch or pen
        // input on a computer that has a mouse, so it is never a reason to draw.
        OverlayMode::Auto => !s.showing && !s.mouse_present,
    }
}

/// Decides when the overlay is drawn. No OS calls: fed with readings and a clock.
#[derive(Debug)]
pub(crate) struct OverlayLogic {
    mode: OverlayMode,
    last_pos: Option<(i32, i32)>,
    last_move: Option<Instant>,
    hide_reason: &'static str,
}

impl OverlayLogic {
    pub(crate) fn new(mode: OverlayMode) -> Self {
        Self {
            mode,
            last_pos: None,
            last_move: None,
            hide_reason: "disarmed",
        }
    }

    /// Why the last [`Self::step`] answered [`Draw::Hidden`], as one fixed word for the
    /// diagnostic trail.
    pub(crate) fn hide_reason(&self) -> &'static str {
        self.hide_reason
    }

    /// `sample` is `None` when disarmed or when the OS refused the reading (secure desktop).
    pub(crate) fn step(&mut self, armed: bool, sample: Option<CursorSample>, now: Instant) -> Draw {
        let Some(s) = sample.filter(|s| armed && os_withholds_pointer(self.mode, s)) else {
            self.hide_reason = match sample {
                _ if !armed => "disarmed",
                // The secure desktop (UAC prompt, lock screen) refuses the reading.
                None => "cursor_unreadable",
                Some(_) if self.mode == OverlayMode::Off => "switched_off",
                Some(s) if s.showing => "os_draws_pointer",
                Some(_) => "mouse_present",
            };
            self.last_pos = None;
            self.last_move = None;
            return Draw::Hidden;
        };
        if self.last_pos != Some((s.x, s.y)) {
            // The first reading after the pointer became invisible counts as motion.
            self.last_pos = Some((s.x, s.y));
            self.last_move = Some(now);
        }
        let still_for = self
            .last_move
            .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        if s.cursor == 0 && still_for > NO_IMAGE_LINGER {
            self.hide_reason = "no_image_idle";
            return Draw::Hidden;
        }
        Draw::At {
            x: s.x,
            y: s.y,
            cursor: s.cursor,
        }
    }

    /// How long the thread may sleep before the next reading. `None`: until the next message.
    pub(crate) fn next_wait(&self, armed: bool, draw: Draw, now: Instant) -> Option<Duration> {
        if !armed {
            return None;
        }
        // `last_pos` is set exactly while the OS withholds the pointer.
        if self.last_pos.is_none() {
            return Some(WAIT_ARMED);
        }
        let moving = self
            .last_move
            .is_some_and(|t| now.saturating_duration_since(t) < MOVING_WINDOW);
        Some(match draw {
            Draw::At { .. } if moving => WAIT_DRAWING,
            _ => WAIT_DRAWING_IDLE,
        })
    }
}

/// First wait before raising the window again when the previous raise left it covered.
const RAISE_BACKOFF_MIN: Duration = Duration::from_millis(16);
/// Longest wait between raises while something stays above the window (a surface Windows keeps
/// above every ordinary window, or another program that insists on being on top).
const RAISE_BACKOFF_MAX: Duration = Duration::from_secs(1);
/// How many windows above ours are examined per reading.
const MAX_WINDOWS_ABOVE: usize = 64;

/// Decides when the drawn pointer is put back above a window that appeared over it.
///
/// A menu, tooltip or taskbar preview that opens goes above every older topmost window, the
/// pointer included. Moving the pointer raises it again as a side effect, but a pointer that
/// rests stays hidden underneath. So the window is raised as soon as something covers it, and if
/// that does not help the attempts thin out instead of fighting for the top place.
#[derive(Debug, Default)]
pub(crate) struct RaisePolicy {
    attempts: u32,
    not_before: Option<Instant>,
}

impl RaisePolicy {
    /// `covered`: a visible window above ours overlaps it. Returns `true` to raise now.
    pub(crate) fn step(&mut self, covered: bool, now: Instant) -> bool {
        if !covered {
            self.reset();
            return false;
        }
        if self.not_before.is_some_and(|t| now < t) {
            return false;
        }
        let wait = RAISE_BACKOFF_MIN
            .saturating_mul(1u32 << self.attempts.min(16))
            .min(RAISE_BACKOFF_MAX);
        self.attempts = self.attempts.saturating_add(1);
        self.not_before = Some(now + wait);
        true
    }

    pub(crate) fn reset(&mut self) {
        self.attempts = 0;
        self.not_before = None;
    }

    /// Raises made since the window was last seen uncovered.
    pub(crate) fn attempts(&self) -> u32 {
        self.attempts
    }
}

/// `true` when two rectangles `(left, top, right, bottom)` share at least one pixel.
pub(crate) fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

/// Build premultiplied BGRA pixels from the same cursor drawn on black and on white.
///
/// This recovers per-pixel alpha for every kind of cursor: 32-bit cursors with an alpha channel,
/// colour cursors with an AND mask, and monochrome cursors. Pixels that invert the screen (drawn
/// lighter on black than on white, like the classic text I-beam) cannot be reproduced in a layered
/// window and become opaque mid-grey, which stays visible on light and dark backgrounds.
pub(crate) fn compose_premultiplied(on_black: &[u32], on_white: &[u32]) -> Vec<u32> {
    on_black
        .iter()
        .zip(on_white)
        .map(|(&b, &w)| {
            let ch = |v: u32, shift: u32| ((v >> shift) & 0xFF) as i32;
            let mut alpha = 0i32;
            let mut inverting = false;
            for shift in [0, 8, 16] {
                let diff = ch(w, shift) - ch(b, shift);
                if diff < -8 {
                    inverting = true;
                }
                alpha = alpha.max(255 - diff.clamp(0, 255));
            }
            if inverting {
                return 0xFF80_8080;
            }
            let a = alpha.clamp(0, 255) as u32;
            let px = |shift: u32| (((b >> shift) & 0xFF).min(a)) << shift;
            (a << 24) | px(16) | px(8) | px(0)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Handle used by `WindowsInject`
// ---------------------------------------------------------------------------

/// Wakes the overlay thread so it re-reads its shared flags.
const WM_OVERLAY_WAKE: u32 = WM_APP + 21;
const OVERLAY_CLASS_NAME: PCWSTR = w!("SeamPointerOverlayWindow");
static REGISTER_OVERLAY_CLASS: Once = Once::new();

/// Set by the window procedure when the desktop changed under the window (display layout, DPI,
/// compositor restart, resume from sleep, theme): the overlay thread then repaints and re-places
/// the pointer instead of trusting what it drew before. One overlay per process.
static REFRESH_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Most events kept between two polls by the engine; older ones win, the rest are counted.
const MAX_PENDING_EVENTS: usize = 256;

struct OverlayShared {
    armed: AtomicBool,
    quit: AtomicBool,
    /// Win32 thread id of the overlay thread once its message queue exists, else `0`.
    thread_id: AtomicU32,
    /// Diagnostic trail, drained by the engine about once a second. Only state changes are
    /// pushed, never one entry per reading.
    events: Mutex<Vec<PointerOverlayEvent>>,
}

impl OverlayShared {
    fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            thread_id: AtomicU32::new(0),
            events: Mutex::new(Vec::new()),
        }
    }

    fn note(&self, event: &'static str, reason: &'static str, n: u32, sample: Option<CursorSample>) {
        // Numbers and fixed words only: no device names or window titles.
        tracing::info!(event, reason, n, "pointer overlay");
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if events.len() < MAX_PENDING_EVENTS {
            events.push(PointerOverlayEvent {
                os_showing: sample.map(|s| s.showing),
                mouse_present: sample.map(|s| s.mouse_present),
                has_image: sample.map(|s| s.cursor != 0),
                ..PointerOverlayEvent::now(event, reason, n)
            });
        }
    }

    fn wake(&self, msg: u32) {
        let tid = self.thread_id.load(Ordering::SeqCst);
        if tid != 0 {
            // SAFETY: `PostThreadMessageW` is thread-safe; a stale id only yields an error.
            let _ = unsafe { PostThreadMessageW(tid, msg, WPARAM(0), LPARAM(0)) };
        }
    }
}

/// Owner of the lazily started `seam-pointer-overlay` thread.
///
/// The thread and its window are created on the first `set_armed(true)`, so a process that is
/// never armed (unit tests, a computer that never holds a shared cursor) creates nothing.
pub(crate) struct PointerOverlay {
    shared: Arc<OverlayShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PointerOverlay {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new(OverlayShared::new()),
            thread: Mutex::new(None),
        }
    }

    /// What the overlay did since the last call, oldest first.
    pub(crate) fn take_events(&self) -> Vec<PointerOverlayEvent> {
        std::mem::take(&mut *self.shared.events.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Non-blocking. Never called per motion event: only when focus, peers or blocks change.
    pub(crate) fn set_armed(&self, armed: bool) {
        self.shared.armed.store(armed, Ordering::Release);
        if armed {
            let mut thread = self.thread.lock().unwrap_or_else(|e| e.into_inner());
            if thread.is_none() {
                let shared = Arc::clone(&self.shared);
                *thread = thread::Builder::new()
                    .name("seam-pointer-overlay".into())
                    .spawn(move || run_overlay_thread(shared))
                    .map_err(|err| {
                        tracing::warn!(error = %err, "failed to start pointer overlay thread");
                    })
                    .ok();
            }
        }
        self.shared.wake(WM_OVERLAY_WAKE);
    }
}

impl Drop for PointerOverlay {
    fn drop(&mut self) {
        self.shared.armed.store(false, Ordering::Release);
        self.shared.quit.store(true, Ordering::SeqCst);
        self.shared.wake(WM_QUIT);
        if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Win32 window and drawing (type-checked only; needs a hardware check)
// ---------------------------------------------------------------------------

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCHITTEST {
        // Belt and braces next to `WS_EX_TRANSPARENT`: never be the hit-test target.
        return LRESULT(HTTRANSPARENT as isize);
    }
    if msg == WM_CLOSE {
        // Nothing may close the pointer but this thread: the default handler would destroy the
        // window and the pointer would be gone until the next start.
        return LRESULT(0);
    }
    if matches!(
        msg,
        WM_DISPLAYCHANGE
            | WM_DPICHANGED
            | WM_SETTINGCHANGE
            | WM_DWMCOMPOSITIONCHANGED
            | WM_POWERBROADCAST
            | WM_THEMECHANGED
    ) {
        REFRESH_REQUESTED.store(true, Ordering::Release);
    }
    // SAFETY: Standard Win32 default message processing.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn read_cursor_sample() -> Option<CursorSample> {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a valid `CURSORINFO` with `cbSize` set.
    unsafe { GetCursorInfo(&mut info) }.ok()?;
    Some(CursorSample {
        showing: info.flags.0 & CURSOR_SHOWING.0 != 0,
        suppressed: info.flags.0 & CURSOR_SUPPRESSED.0 != 0,
        // SAFETY: `GetSystemMetrics` takes a plain metric id.
        mouse_present: unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } != 0,
        cursor: info.hCursor.0 as isize,
        x: info.ptScreenPos.x,
        y: info.ptScreenPos.y,
    })
}

/// A 32-bit top-down DIB section selected into its own memory DC.
pub(super) struct Canvas {
    pub(super) dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u32,
    width: i32,
    height: i32,
}

impl Canvas {
    pub(super) fn new(width: i32, height: i32) -> Option<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: A memory DC compatible with the screen; released in `Drop`.
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.is_invalid() {
            return None;
        }
        let mut bits: *mut c_void = std::ptr::null_mut();
        // SAFETY: `info` describes a 32-bit DIB; `bits` receives the pixel pointer owned by the
        // returned bitmap.
        let bitmap = unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) };
        let bitmap = match bitmap {
            Ok(b) if !bits.is_null() => b,
            _ => {
                // SAFETY: `dc` was created above and is not used again.
                let _ = unsafe { DeleteDC(dc) };
                return None;
            }
        };
        // SAFETY: Both handles are valid and owned by this canvas.
        let previous = unsafe { SelectObject(dc, bitmap.into()) };
        Some(Self {
            dc,
            bitmap,
            previous,
            bits: bits.cast(),
            width,
            height,
        })
    }

    pub(super) fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: The DIB section holds exactly `width * height` 32-bit pixels and lives as long
        // as `self.bitmap`.
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.width * self.height) as usize) }
    }

    fn draw_on(&mut self, background: u32, cursor: HCURSOR) -> Option<Vec<u32>> {
        self.pixels().fill(background);
        // SAFETY: `self.dc` holds our DIB; `cursor` is a cursor handle reported by the OS. A stale
        // handle makes the call fail, which we report as `None`.
        unsafe {
            DrawIconEx(
                self.dc,
                0,
                0,
                HICON(cursor.0),
                self.width,
                self.height,
                0,
                None,
                DI_NORMAL,
            )
        }
        .ok()?;
        // SAFETY: Plain flush of this thread's batched GDI calls before the DIB bits are read.
        let _ = unsafe { GdiFlush() };
        Some(self.pixels().to_vec())
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: Restores the DC's original bitmap, then frees the objects this canvas created.
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Size and hot spot of a cursor, in physical pixels.
fn cursor_metrics(cursor: HCURSOR) -> Option<(i32, i32, i32, i32)> {
    let mut info = ICONINFO::default();
    // SAFETY: `info` is a valid out structure; the two bitmaps it returns are freed below.
    unsafe { GetIconInfo(HICON(cursor.0), &mut info) }.ok()?;
    let mut mask = BITMAP::default();
    // SAFETY: `mask` is a valid `BITMAP` buffer of the size passed.
    let got = unsafe {
        GetObjectW(
            info.hbmMask.into(),
            size_of::<BITMAP>() as i32,
            Some((&mut mask as *mut BITMAP).cast()),
        )
    };
    let monochrome = info.hbmColor.is_invalid();
    // SAFETY: `GetIconInfo` transfers ownership of both bitmaps to the caller.
    unsafe {
        let _ = DeleteObject(info.hbmMask.into());
        if !monochrome {
            let _ = DeleteObject(info.hbmColor.into());
        }
    }
    if got == 0 {
        return None;
    }
    // A monochrome cursor stores its AND and XOR masks stacked in one bitmap.
    let height = if monochrome { mask.bmHeight / 2 } else { mask.bmHeight };
    let (w, h) = (mask.bmWidth, height);
    if w <= 0 || h <= 0 || w > MAX_CURSOR_EDGE || h > MAX_CURSOR_EDGE {
        return None;
    }
    Some((w, h, info.xHotspot as i32, info.yHotspot as i32))
}

struct OverlayWindow {
    hwnd: HWND,
    arrow: HCURSOR,
    visible: bool,
    /// Cursor handle the window currently shows and its hot spot.
    shown_cursor: Option<(isize, i32, i32)>,
    last_origin: Option<(i32, i32)>,
    raise: RaisePolicy,
    /// When the image was last painted; a resting pointer is repainted every [`REPAINT_PERIOD`].
    painted_at: Instant,
    /// The last paint attempt failed for the cursor and for the fallback arrow.
    paint_failed: bool,
    /// A `still_covered` entry was already written for the current cover.
    cover_reported: bool,
    /// The window was found away from where it was put and this was already written down.
    misplaced: bool,
}

/// A resting pointer is painted again this often. Nothing tells a window that its layered image
/// was lost or that a cursor handle now names another image, so it is simply refreshed.
const REPAINT_PERIOD: Duration = Duration::from_secs(2);
/// After this many raises in a row the cover is reported once as one that does not go away.
const STILL_COVERED_ATTEMPTS: u32 = 5;
/// Wait before trying again to create the window after a failure.
const CREATE_RETRY: Duration = Duration::from_secs(2);

/// Z-order band of a window (`1` ordinary desktop windows, higher values the system surfaces
/// that stay above every ordinary window), or `0` when Windows does not tell. Diagnostics only.
fn window_band(hwnd: HWND) -> u32 {
    type GetWindowBand = unsafe extern "system" fn(HWND, *mut u32) -> BOOL;
    static GET_WINDOW_BAND: OnceLock<Option<GetWindowBand>> = OnceLock::new();
    let get = GET_WINDOW_BAND.get_or_init(|| {
        // SAFETY: `user32.dll` is loaded in every process that owns a window. `GetWindowBand` is
        // exported by it since Windows 8 with this signature; when it is absent we get `None`.
        unsafe {
            let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
            let proc = GetProcAddress(user32, s!("GetWindowBand"))?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, GetWindowBand>(proc))
        }
    });
    let mut band = 0u32;
    // SAFETY: `band` is a valid out value; a stale handle only makes the call fail.
    match get {
        Some(get) if unsafe { get(hwnd, &mut band) }.as_bool() => band,
        _ => 0,
    }
}

fn window_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    let mut rc = RECT::default();
    // SAFETY: `rc` is a valid out structure; a stale handle only makes the call fail.
    unsafe { GetWindowRect(hwnd, &mut rc) }.ok()?;
    (rc.right > rc.left && rc.bottom > rc.top).then_some((rc.left, rc.top, rc.right, rc.bottom))
}

/// `true` for a window that is formally visible but that the compositor does not show.
fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a valid 4-byte out value of the size passed.
    let got = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    got.is_ok() && cloaked != 0
}

impl OverlayWindow {
    fn create() -> Option<Self> {
        // SAFETY: `GetModuleHandleW(None)` returns the current executable module handle.
        let hinstance = unsafe { GetModuleHandleW(None) }.ok();
        REGISTER_OVERLAY_CLASS.call_once(|| {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(overlay_wnd_proc),
                hInstance: hinstance.map(Into::into).unwrap_or_default(),
                lpszClassName: OVERLAY_CLASS_NAME,
                ..Default::default()
            };
            // SAFETY: `wc` uses a static class name and a valid window procedure.
            unsafe {
                RegisterClassW(&wc);
            }
        });
        // SAFETY: Registered class, valid styles; the window starts hidden (no `WS_VISIBLE`).
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOPMOST,
                OVERLAY_CLASS_NAME,
                w!("SeamPointerOverlay"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                hinstance.map(Into::into),
                None,
            )
        }
        .map_err(|err| tracing::warn!(error = %err, "failed to create pointer overlay window"))
        .ok()?;
        // Hovering a taskbar preview makes Windows "peek" at that window and turn every other
        // window into an empty outline. The drawn pointer must stay, like the real one does.
        let exclude: i32 = 1;
        // SAFETY: `hwnd` is our window; the attribute is a 4-byte BOOL read during the call. It
        // is a property of this window only and ends with it.
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_EXCLUDED_FROM_PEEK,
                (&exclude as *const i32).cast(),
                size_of::<i32>() as u32,
            )
        };
        // SAFETY: Loads the shared system arrow; shared cursors are never destroyed.
        let arrow = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
        Some(Self {
            hwnd,
            arrow,
            visible: false,
            shown_cursor: None,
            last_origin: None,
            raise: RaisePolicy::default(),
            painted_at: Instant::now(),
            paint_failed: false,
            cover_reported: false,
            misplaced: false,
        })
    }

    /// `false` once the window was destroyed behind this thread's back.
    fn is_alive(&self) -> bool {
        // SAFETY: Plain validity query on a window handle.
        unsafe { IsWindow(Some(self.hwnd)) }.as_bool()
    }

    /// Forget what was painted and where, so the next reading paints and places it again.
    fn invalidate(&mut self) {
        self.shown_cursor = None;
        self.last_origin = None;
    }

    /// The first visible window above ours in the Z order that overlaps it.
    fn covering_window(&self) -> Option<HWND> {
        let own = window_rect(self.hwnd)?;
        let mut above = self.hwnd;
        for _ in 0..MAX_WINDOWS_ABOVE {
            // SAFETY: Plain Z-order query; fails at the top of the order or for a stale handle.
            let Ok(next) = (unsafe { GetWindow(above, GW_HWNDPREV) }) else {
                break;
            };
            if next.is_invalid() {
                break;
            }
            above = next;
            // SAFETY: Plain visibility query on a window handle.
            if unsafe { IsWindowVisible(above) }.as_bool()
                && window_rect(above).is_some_and(|rc| rects_overlap(own, rc))
                && !is_cloaked(above)
            {
                return Some(above);
            }
        }
        None
    }

    fn hide(&mut self) {
        if self.visible {
            // SAFETY: `self.hwnd` is our window, owned by this thread.
            let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
            self.visible = false;
            self.last_origin = None;
            self.raise.reset();
            self.cover_reported = false;
        }
    }

    /// Paint `cursor` into the layered window. Returns its hot spot.
    fn paint(&mut self, cursor: HCURSOR) -> Option<(i32, i32)> {
        let (w, h, hot_x, hot_y) = cursor_metrics(cursor)?;
        let mut canvas = Canvas::new(w, h)?;
        let on_black = canvas.draw_on(0x0000_0000, cursor)?;
        let on_white = canvas.draw_on(0x00FF_FFFF, cursor)?;
        let composed = compose_premultiplied(&on_black, &on_white);
        if composed.iter().all(|px| px >> 24 == 0) {
            return None; // Fully transparent image: nothing worth showing.
        }
        canvas.pixels().copy_from_slice(&composed);

        let size = SIZE { cx: w, cy: h };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: `self.hwnd` is our layered window; `canvas.dc` holds a premultiplied 32-bit DIB
        // of `size`; all pointers reference live stack values.
        unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                None,
                None,
                Some(&size),
                Some(canvas.dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        }
        .ok()?;
        Some((hot_x, hot_y))
    }

    fn show_at(&mut self, x: i32, y: i32, cursor: isize, log: &OverlayShared) {
        // SAFETY: Plain visibility query on our own window.
        if self.visible && !unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            // Something hid the window behind this thread's back: show and place it again.
            self.visible = false;
            self.invalidate();
            log.note("reshown", "hidden_by_system", 0, None);
        }
        if self.visible && self.painted_at.elapsed() >= REPAINT_PERIOD {
            self.shown_cursor = None;
        }
        if self.shown_cursor.map(|(c, _, _)| c) != Some(cursor) {
            let handle = if cursor == 0 {
                self.arrow
            } else {
                HCURSOR(cursor as *mut c_void)
            };
            let hot = self.paint(handle).or_else(|| {
                // An image the OS would not let us draw: fall back to the arrow.
                (handle != self.arrow).then(|| self.paint(self.arrow)).flatten()
            });
            let Some((hot_x, hot_y)) = hot else {
                self.shown_cursor = None;
                self.hide();
                if !self.paint_failed {
                    self.paint_failed = true;
                    log.note("hidden", "paint_failed", 0, None);
                }
                return;
            };
            if self.paint_failed {
                self.paint_failed = false;
                log.note("shown", "paint_recovered", 0, None);
            }
            self.painted_at = Instant::now();
            self.shown_cursor = Some((cursor, hot_x, hot_y));
        }
        let Some((_, hot_x, hot_y)) = self.shown_cursor else {
            return;
        };
        let origin = (x.saturating_sub(hot_x), y.saturating_sub(hot_y));
        let resting = self.visible && self.last_origin == Some(origin);
        // Windows moves windows by itself when the display layout changes.
        let in_place = window_rect(self.hwnd).is_none_or(|rc| (rc.0, rc.1) == origin);
        if resting && in_place {
            self.misplaced = false;
            // Resting: nothing re-raises the window, so check that nothing opened over it.
            let cover = self.covering_window();
            let attempts_before = self.raise.attempts();
            if cover.is_none() && attempts_before > 0 {
                self.cover_reported = false;
                log.note("uncovered", "cover_gone", attempts_before, None);
            }
            if self.raise.step(cover.is_some(), Instant::now()) {
                // The band is only reported. Raising is tried either way, as in 0.8.2.
                let band = cover.map_or(0, window_band);
                if attempts_before == 0 {
                    log.note("raised", "covered", band, None);
                } else if self.raise.attempts() >= STILL_COVERED_ATTEMPTS && !self.cover_reported {
                    self.cover_reported = true;
                    let kind = match band {
                        0 => "unknown_window",
                        1 => "other_window",
                        // A surface Windows keeps above every ordinary window.
                        _ => "system_surface",
                    };
                    log.note("still_covered", kind, band, None);
                }
                // SAFETY: `self.hwnd` is our window. Z order only: no move, resize or activation.
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    );
                }
            }
            return;
        }
        if resting && !self.misplaced {
            // Written once per episode: if the window cannot be put back, do not fill the file.
            self.misplaced = true;
            log.note("replaced", "moved_by_system", 0, None);
        }
        self.raise.reset();
        self.cover_reported = false;
        // SAFETY: `self.hwnd` is our window, owned by this thread. No activation, no resize.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                origin.0,
                origin.1,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            if !self.visible {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
        self.visible = true;
        self.last_origin = Some(origin);
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        // SAFETY: `self.hwnd` is our window, destroyed on its owning thread.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

fn run_overlay_thread(shared: Arc<OverlayShared>) {
    let mut msg = MSG::default();
    // SAFETY: The first message call creates this thread's queue so that `PostThreadMessageW`
    // can reach it.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
    // SAFETY: Plain query of the calling thread's id.
    // SeqCst with `quit`: either this thread sees the quit flag or `Drop` sees the thread id.
    shared.thread_id.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);

    let mut logic = OverlayLogic::new(OverlayMode::from_env());
    // Created on first need, so an armed computer with a mouse never owns the window.
    let mut window: Option<OverlayWindow> = None;
    // A failed create is tried again later: one refusal must not end the pointer for good.
    let mut create_retry_at: Option<Instant> = None;
    let mut drawing = false;

    'run: loop {
        // SAFETY: Standard message pump for this thread's queue and window.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                break 'run;
            }
            // SAFETY: `msg` was filled by `PeekMessageW`.
            unsafe {
                DispatchMessageW(&msg);
            }
        }
        if shared.quit.load(Ordering::SeqCst) {
            break;
        }

        let armed = shared.armed.load(Ordering::Acquire);
        let sample = if armed { read_cursor_sample() } else { None };
        let now = Instant::now();
        let draw = logic.step(armed, sample, now);

        let now_drawing = matches!(draw, Draw::At { .. });
        if now_drawing != drawing {
            drawing = now_drawing;
            // Numbers only: no device names or window titles.
            tracing::info!(
                drawing,
                armed,
                showing = sample.map(|s| s.showing),
                suppressed = sample.map(|s| s.suppressed),
                mouse_present = sample.map(|s| s.mouse_present),
                has_image = sample.map(|s| s.cursor != 0),
                "pointer overlay state changed"
            );
            if drawing {
                let why = if logic.mode == OverlayMode::Force { "forced" } else { "no_mouse" };
                shared.note("shown", why, 0, sample);
            } else {
                shared.note("hidden", logic.hide_reason(), 0, sample);
            }
        }
        if REFRESH_REQUESTED.swap(false, Ordering::AcqRel) {
            if let Some(win) = window.as_mut() {
                win.invalidate();
                if win.visible {
                    shared.note("refreshed", "system_change", 0, None);
                }
            }
        }

        match draw {
            Draw::Hidden => {
                if let Some(win) = window.as_mut() {
                    win.hide();
                }
            }
            Draw::At { x, y, cursor } => {
                if window.as_ref().is_some_and(|win| !win.is_alive()) {
                    // Destroyed behind this thread's back: make a new one.
                    window = None;
                    create_retry_at = None;
                    shared.note("recreated", "window_gone", 0, None);
                }
                if window.is_none() && create_retry_at.is_none_or(|at| now >= at) {
                    window = OverlayWindow::create();
                    if window.is_none() {
                        if create_retry_at.is_none() {
                            shared.note("hidden", "create_failed", 0, None);
                        }
                        create_retry_at = Some(now + CREATE_RETRY);
                    } else if create_retry_at.take().is_some() {
                        shared.note("shown", "create_recovered", 0, None);
                    }
                }
                if let Some(win) = window.as_mut() {
                    win.show_at(x, y, cursor, &shared);
                }
            }
        }

        let timeout = logic
            .next_wait(armed, draw, now)
            .map_or(u32::MAX, |d| d.as_millis() as u32);
        // SAFETY: No handles; returns on the timeout or as soon as any message is queued.
        let _ = unsafe { MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
    }

    shared.thread_id.store(0, Ordering::Release);
    drop(window);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(showing: bool, suppressed: bool, mouse_present: bool) -> CursorSample {
        CursorSample {
            showing,
            suppressed,
            mouse_present,
            cursor: 0x1234,
            x: 100,
            y: 200,
        }
    }

    #[test]
    fn overlay_mode_parses_env_values() {
        assert_eq!(OverlayMode::parse(None), OverlayMode::Auto);
        assert_eq!(OverlayMode::parse(Some("")), OverlayMode::Auto);
        assert_eq!(OverlayMode::parse(Some("auto")), OverlayMode::Auto);
        assert_eq!(OverlayMode::parse(Some(" off ")), OverlayMode::Off);
        assert_eq!(OverlayMode::parse(Some("0")), OverlayMode::Off);
        assert_eq!(OverlayMode::parse(Some("force")), OverlayMode::Force);
    }

    #[test]
    fn computer_with_a_mouse_is_never_drawn_over() {
        let auto = OverlayMode::Auto;
        // The OS draws the pointer: nothing to do, with or without a mouse.
        assert!(!os_withholds_pointer(auto, &sample(true, false, true)));
        assert!(!os_withholds_pointer(auto, &sample(true, false, false)));
        // An application hid the pointer on a computer that has a mouse: leave it hidden.
        assert!(!os_withholds_pointer(auto, &sample(false, false, true)));
    }

    #[test]
    fn pointer_is_drawn_only_without_a_mouse() {
        let auto = OverlayMode::Auto;
        assert!(os_withholds_pointer(auto, &sample(false, false, false)));
        assert!(os_withholds_pointer(auto, &sample(false, true, false)));
        // Touch or pen input on a computer with a mouse: Windows hides the pointer on purpose.
        assert!(!os_withholds_pointer(auto, &sample(false, true, true)));
        assert_eq!(OverlayMode::parse(Some(" Force ")), OverlayMode::Force);
        assert_eq!(OverlayMode::parse(Some("Off")), OverlayMode::Off);
    }

    #[test]
    fn overrides_force_and_disable() {
        let hidden_with_mouse = sample(false, false, true);
        assert!(os_withholds_pointer(OverlayMode::Force, &hidden_with_mouse));
        assert!(!os_withholds_pointer(OverlayMode::Force, &sample(true, false, false)));
        assert!(!os_withholds_pointer(OverlayMode::Off, &sample(false, true, false)));
    }

    #[test]
    fn draws_only_while_armed_and_hides_on_every_exit() {
        let mut logic = OverlayLogic::new(OverlayMode::Auto);
        let t0 = Instant::now();
        let no_mouse = sample(false, false, false);

        // Disarmed: never drawn, whatever the OS reports; the thread sleeps until a message.
        assert_eq!(logic.step(false, Some(no_mouse), t0), Draw::Hidden);
        assert_eq!(logic.next_wait(false, Draw::Hidden, t0), None);

        // Armed on a computer without a mouse: drawn at the cursor with its image.
        let draw = logic.step(true, Some(no_mouse), t0);
        assert_eq!(draw, Draw::At { x: 100, y: 200, cursor: 0x1234 });
        assert_eq!(logic.next_wait(true, draw, t0), Some(WAIT_DRAWING));

        // A mouse is plugged in and the OS draws its own pointer: hidden at once.
        let t1 = t0 + Duration::from_millis(10);
        assert_eq!(logic.step(true, Some(sample(true, false, true)), t1), Draw::Hidden);
        assert_eq!(logic.next_wait(true, Draw::Hidden, t1), Some(WAIT_ARMED));

        // Unplugged again, then the cursor leaves this computer (disarm): hidden.
        assert!(matches!(logic.step(true, Some(no_mouse), t1), Draw::At { .. }));
        assert_eq!(logic.step(false, None, t1), Draw::Hidden);

        // The OS refuses the reading (secure desktop): hidden.
        assert!(matches!(logic.step(true, Some(no_mouse), t1), Draw::At { .. }));
        assert_eq!(logic.step(true, None, t1), Draw::Hidden);
    }

    #[test]
    fn follows_the_cursor_and_slows_down_when_still() {
        let mut logic = OverlayLogic::new(OverlayMode::Auto);
        let t0 = Instant::now();
        let mut s = sample(false, true, false);
        assert!(matches!(logic.step(true, Some(s), t0), Draw::At { x: 100, y: 200, .. }));

        s.x = 140;
        s.y = 260;
        let t1 = t0 + Duration::from_millis(4);
        let draw = logic.step(true, Some(s), t1);
        assert_eq!(draw, Draw::At { x: 140, y: 260, cursor: 0x1234 });
        assert_eq!(logic.next_wait(true, draw, t1), Some(WAIT_DRAWING));

        // Still for a while: keeps drawing (a real image is known) but polls slowly.
        let t2 = t1 + Duration::from_secs(60);
        let draw = logic.step(true, Some(s), t2);
        assert_eq!(draw, Draw::At { x: 140, y: 260, cursor: 0x1234 });
        assert_eq!(logic.next_wait(true, draw, t2), Some(WAIT_DRAWING_IDLE));
    }

    #[test]
    fn fallback_arrow_fades_when_no_image_and_returns_on_motion() {
        let mut logic = OverlayLogic::new(OverlayMode::Auto);
        let t0 = Instant::now();
        let mut s = sample(false, false, false);
        s.cursor = 0;

        assert_eq!(logic.step(true, Some(s), t0), Draw::At { x: 100, y: 200, cursor: 0 });
        let t1 = t0 + NO_IMAGE_LINGER;
        assert!(matches!(logic.step(true, Some(s), t1), Draw::At { .. }));

        let t2 = t1 + Duration::from_millis(1);
        assert_eq!(logic.step(true, Some(s), t2), Draw::Hidden);
        // Still watching for motion, at the slow rate.
        assert_eq!(logic.next_wait(true, Draw::Hidden, t2), Some(WAIT_DRAWING_IDLE));

        s.x += 1;
        let t3 = t2 + Duration::from_secs(10);
        assert_eq!(logic.step(true, Some(s), t3), Draw::At { x: 101, y: 200, cursor: 0 });
    }

    #[test]
    fn compose_recovers_alpha_from_black_and_white_renders() {
        // Untouched pixel: black stays black, white stays white -> fully transparent.
        // Opaque red: same on both backgrounds -> opaque red.
        // Half-transparent white: 128 on black, 255 on white -> alpha 128, premultiplied 128.
        // Screen-inverting pixel: white on black, black on white -> opaque mid-grey.
        let on_black = [0x0000_0000, 0x00FF_0000, 0x0080_8080, 0x00FF_FFFF];
        let on_white = [0x00FF_FFFF, 0x00FF_0000, 0x00FF_FFFF, 0x0000_0000];
        assert_eq!(
            compose_premultiplied(&on_black, &on_white),
            vec![0x0000_0000, 0xFFFF_0000, 0x8080_8080, 0xFF80_8080]
        );
    }

    #[test]
    fn compose_ignores_alpha_bytes_written_by_gdi_and_keeps_premultiplication() {
        // GDI may leave anything in the top byte; colour must never exceed alpha.
        let out = compose_premultiplied(&[0xAB40_2010], &[0xCDBF_9F8F]);
        let a = out[0] >> 24;
        assert_eq!(a, 128);
        for shift in [0, 8, 16] {
            assert!((out[0] >> shift) & 0xFF <= a);
        }
    }

    #[test]
    fn resting_pointer_is_raised_at_once_when_something_opens_over_it() {
        let mut policy = RaisePolicy::default();
        let t0 = Instant::now();

        // Nothing above the pointer: never raised.
        assert!(!policy.step(false, t0));
        assert!(!policy.step(false, t0 + Duration::from_secs(5)));

        // A menu opens over the resting pointer: raised on that very reading.
        let t1 = t0 + Duration::from_secs(6);
        assert!(policy.step(true, t1));
        // The raise worked: quiet again, and the next cover is again handled at once.
        assert!(!policy.step(false, t1 + Duration::from_millis(4)));
        assert!(policy.step(true, t1 + Duration::from_millis(8)));
    }

    #[test]
    fn raising_backs_off_while_something_stays_above_the_pointer() {
        let mut policy = RaisePolicy::default();
        let t0 = Instant::now();
        let mut raises = Vec::new();
        // A surface Windows keeps above everything covers the pointer for five seconds, read
        // every 4 ms.
        for step in 0..1250u32 {
            let now = t0 + Duration::from_millis(4) * step;
            if policy.step(true, now) {
                raises.push(now.duration_since(t0));
            }
        }
        // First attempt at once, then 16, 32, 64 ... ms apart, and never more often than once a
        // second in the long run: no fight for the top place.
        assert_eq!(raises[0], Duration::ZERO);
        assert_eq!(raises[1], Duration::from_millis(16));
        assert_eq!(raises[2], Duration::from_millis(48));
        assert!(raises.len() <= 12, "{} raises in five seconds", raises.len());
        let last_gap = raises[raises.len() - 1] - raises[raises.len() - 2];
        assert_eq!(last_gap, RAISE_BACKOFF_MAX);

        // The surface closes and a tooltip appears later: handled at once again.
        let later = t0 + Duration::from_secs(6);
        assert!(!policy.step(false, later));
        assert!(policy.step(true, later + Duration::from_millis(4)));

        // Hiding or moving the pointer forgets the back-off too.
        policy.reset();
        assert!(policy.step(true, later + Duration::from_millis(5)));
    }

    #[test]
    fn overlap_needs_a_shared_pixel() {
        let pointer = (100, 100, 132, 132);
        assert!(rects_overlap(pointer, (0, 0, 1920, 1080)));
        assert!(rects_overlap(pointer, (131, 131, 200, 200)));
        assert!(rects_overlap((131, 131, 200, 200), pointer));
        // Touching edges and windows elsewhere do not cover it.
        assert!(!rects_overlap(pointer, (132, 100, 300, 132)));
        assert!(!rects_overlap(pointer, (100, 132, 132, 300)));
        assert!(!rects_overlap(pointer, (0, 0, 100, 100)));
        assert!(!rects_overlap(pointer, (500, 500, 600, 600)));
    }

    #[test]
    fn every_hide_has_a_reason_for_the_diagnostic_trail() {
        let t0 = Instant::now();
        let no_mouse = sample(false, false, false);
        let mut logic = OverlayLogic::new(OverlayMode::Auto);

        assert_eq!(logic.step(false, Some(no_mouse), t0), Draw::Hidden);
        assert_eq!(logic.hide_reason(), "disarmed");
        // The secure desktop refuses the reading.
        assert_eq!(logic.step(true, None, t0), Draw::Hidden);
        assert_eq!(logic.hide_reason(), "cursor_unreadable");
        // Windows draws its own pointer.
        assert_eq!(logic.step(true, Some(sample(true, false, false)), t0), Draw::Hidden);
        assert_eq!(logic.hide_reason(), "os_draws_pointer");
        // A pointing device is reported although nothing is drawn: left to Windows.
        assert_eq!(logic.step(true, Some(sample(false, true, true)), t0), Draw::Hidden);
        assert_eq!(logic.hide_reason(), "mouse_present");
        // No cursor image and no motion for a while: the fallback arrow goes away.
        let mut blank = no_mouse;
        blank.cursor = 0;
        assert!(matches!(logic.step(true, Some(blank), t0), Draw::At { .. }));
        let later = t0 + NO_IMAGE_LINGER + Duration::from_millis(1);
        assert_eq!(logic.step(true, Some(blank), later), Draw::Hidden);
        assert_eq!(logic.hide_reason(), "no_image_idle");

        let mut off = OverlayLogic::new(OverlayMode::Off);
        assert_eq!(off.step(true, Some(no_mouse), t0), Draw::Hidden);
        assert_eq!(off.hide_reason(), "switched_off");
    }

    #[test]
    fn events_are_kept_in_order_bounded_and_handed_over_once() {
        let overlay = PointerOverlay::new();
        assert!(overlay.take_events().is_empty());
        overlay.shared.note("shown", "no_mouse", 0, Some(sample(false, true, false)));
        overlay.shared.note("raised", "covered", 1, None);
        let events = overlay.take_events();
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].event, events[0].reason), ("shown", "no_mouse"));
        assert_eq!(
            (events[0].os_showing, events[0].mouse_present, events[0].has_image),
            (Some(false), Some(false), Some(true))
        );
        assert_eq!((events[1].event, events[1].n, events[1].os_showing), ("raised", 1, None));
        assert!(events[0].unix_ms > 1_600_000_000_000 && events[0].unix_ms <= events[1].unix_ms);
        assert!(overlay.take_events().is_empty());

        // Nobody polls: memory stays bounded.
        for _ in 0..MAX_PENDING_EVENTS + 50 {
            overlay.shared.note("raised", "covered", 1, None);
        }
        assert_eq!(overlay.take_events().len(), MAX_PENDING_EVENTS);
    }

    /// Runs the real window code without ever showing the window: nothing appears on screen and
    /// the cursor is not touched.
    #[test]
    fn a_never_shown_window_paints_survives_close_and_is_known_dead_when_destroyed() {
        let mut win = OverlayWindow::create().expect("overlay window");
        assert!(win.is_alive());
        assert!(!win.visible);
        // Ordinary desktop band where Windows tells; `0` where it does not.
        assert!(matches!(window_band(win.hwnd), 0 | 1), "band {}", window_band(win.hwnd));
        // The system arrow goes through the whole image path.
        assert!(win.paint(win.arrow).is_some());

        // `WM_CLOSE` from anywhere must not destroy the pointer.
        // SAFETY: Our own window on its own thread.
        unsafe { windows::Win32::UI::WindowsAndMessaging::SendMessageW(win.hwnd, WM_CLOSE, None, None) };
        assert!(win.is_alive());

        // A desktop change asks for a repaint.
        REFRESH_REQUESTED.store(false, Ordering::Release);
        // SAFETY: As above.
        unsafe { windows::Win32::UI::WindowsAndMessaging::SendMessageW(win.hwnd, WM_DISPLAYCHANGE, None, None) };
        assert!(REFRESH_REQUESTED.swap(false, Ordering::AcqRel));

        // Destroyed behind our back: detected, so the thread can make a new one.
        // SAFETY: Our own window on its own thread.
        let _ = unsafe { DestroyWindow(win.hwnd) };
        assert!(!win.is_alive());
    }

    #[test]
    fn overlay_handle_creates_nothing_until_armed() {
        let overlay = PointerOverlay::new();
        overlay.set_armed(false);
        assert!(overlay.thread.lock().unwrap().is_none());
        assert_eq!(overlay.shared.thread_id.load(Ordering::Acquire), 0);
    }
}
