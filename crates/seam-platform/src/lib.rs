//! OS abstraction layer for display enumeration, global input capture, and input injection.
//!
//! # Coordinate System & Units
//!
//! All coordinates and sizes crossing this crate are expressed in **logical units**:
//! - **Windows**: device-independent pixels (DIP = physical pixels / per-monitor DPI scale).
//!   The desktop coordinate space origin `(0, 0)` is the top-left corner of the primary display,
//!   with `+x` pointing right and `+y` pointing down. Secondary displays may have negative
//!   `local_x` or `local_y` coordinates.
//! - **macOS**: Quartz points (`CGDisplayBounds` / `CGEventGetLocation`).
//!   The desktop coordinate space origin `(0, 0)` is the top-left corner of the primary display,
//!   with `+x` pointing right and `+y` pointing down.
//!
//! Display-local coordinates `(x, y)` passed to [`Inject::move_abs`] or returned by
//! [`Inject::cursor_pos`] are relative to that display's own top-left corner `(0.0, 0.0)`,
//! spanning `[0.0, width)` horizontally and `[0.0, height)` vertically in logical units.

use anyhow::Result;
use seam_proto::{Button, DisplayInfo};
use serde::{Deserialize, Serialize};

#[cfg(windows)]
mod windows;

// Linux reuses the pure cursor walk in `macos::logic`; nothing else of the module is built there.
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
mod macos;

#[cfg(any(test, target_os = "linux"))]
pub mod linux;

mod cue;
pub use cue::CueSurface;

pub mod warp;

pub mod standstill;

#[cfg_attr(target_os = "linux", allow(dead_code))]
mod remainder;

/// Marker value attached to events injected by Seam so the capture backend can ignore its own
/// synthetic events (`dwExtraInfo` on Windows, `kCGEventSourceUserData` on macOS).
pub const SEAM_MAGIC: u32 = 0x5345_414D;

/// Returns `true` when `SEAM_TRACE_FOCUS=1` (or `true`/`yes`) is set in the environment, enabling
/// privacy-safe `info`-level diagnostics for focus/cursor placement without personal data or
/// device names. Cached once per process for zero overhead when disabled.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) fn trace_focus_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SEAM_TRACE_FOCUS")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
    })
}

/// Monotonic milliseconds including system suspend, for detecting gaps in
/// local input service even when the OS missed its power notification.
pub fn uptime_ms() -> u64 {
    #[cfg(windows)]
    unsafe {
        ::windows::Win32::System::SystemInformation::GetTickCount64()
    }
    #[cfg(target_os = "macos")]
    {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW_APPROX, &mut time);
        }
        time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000
    }
    // `Instant` is `CLOCK_MONOTONIC` on Linux, which stands still while the computer sleeps.
    #[cfg(target_os = "linux")]
    {
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: writes one `timespec` that lives for the call.
        unsafe {
            libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time);
        }
        time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis() as u64
    }
}

/// Specific OS permission kind to prompt/open settings for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionKind {
    Accessibility,
    InputMonitoring,
}

/// OS permission status required for global input capture and injection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionStatus {
    /// macOS: Accessibility permission (`AXIsProcessTrusted`) granted.
    /// Windows: always `true`.
    pub accessibility: bool,
    /// macOS: Input Monitoring permission (`CGPreflightListenEventAccess`) granted.
    /// Windows: always `true`.
    pub input_monitoring: bool,
    /// Windows: whether the current process is running elevated (required only to inject
    /// into elevated/administrator windows). macOS: `false`.
    pub elevated: bool,
    /// Optional human-readable guidance or caveat for the UI.
    pub note: Option<String>,
}

impl PermissionStatus {
    /// Returns `true` if the process has the minimum OS permissions needed to run.
    pub fn can_operate(&self) -> bool {
        self.accessibility && self.input_monitoring
    }
}

/// Software-injected input event from a third-party local driver or utility
/// (e.g., Logitech Options+, touchpad drivers, pen/tablet, on-screen keyboard, IME)
/// captured while grabbed. Forwarded to the remote host when `combine_devices == true`,
/// suppressed locally without triggering `FocusTake` when `combine_devices == false`,
/// and never allowed to trigger the emergency release hotkey.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SyntheticInput {
    Move { dx: f64, dy: f64 },
    Button { button: Button, down: bool },
    Scroll(seam_proto::ScrollEvent),
    Key { usage: u16, down: bool },
}

/// A single local input event delivered by [`Capture`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CapturedEvent {
    /// Pointer motion.
    ///
    /// - `(x, y)`: cursor position in this host's desktop logical coordinate space
    ///   (matching [`DisplayInfo::local_x`] / [`DisplayInfo::local_y`], origin at top-left
    ///   of the primary display, `+x` right, `+y` down).
    /// - `(dx, dy)`: relative movement delta in logical units, already accelerated by the
    ///   source OS. While grabbed, `(dx, dy)` continues to report raw/unclamped movement deltas.
    Move { x: f64, y: f64, dx: f64, dy: f64 },
    /// A physical report consisting entirely of our own placement displacement.
    /// Count it without using its position as a new cursor or crossing baseline.
    ReturnJump,
    /// Mouse button press (`down = true`) or release (`down = false`).
    Button { button: Button, down: bool },
    /// Scroll wheel or trackpad scroll event.
    ///
    /// - `precise = true`: pixel/point deltas (e.g., trackpad smooth scrolling).
    /// - `precise = false`: wheel notches where `120.0` equals one standard detent.
    Wheel { dx: f64, dy: f64, precise: bool },
    /// v0.2: scroll with device class and gesture/momentum phases. Backends that can tell a
    /// mouse wheel from a trackpad emit this INSTEAD of [`CapturedEvent::Wheel`].
    Scroll(seam_proto::ScrollEvent),
    /// Keyboard press (`down = true`) or release (`down = false`).
    ///
    /// `usage` is a USB HID Usage Page `0x07` code (see `seam_proto::keymap`).
    Key { usage: u16, down: bool },
    /// Foreign software-injected input. Key/button events also reach the sink after ungrab
    /// to balance held inputs. Seam's own stamped injections always bypass capture.
    Synthetic(SyntheticInput),
    /// The backend detected the emergency hotkey (Ctrl+Alt+Shift+Esc) and has already
    /// force-ungrabbed locally. The engine must unconditionally return to Local, send
    /// Leave to the focus host and release everything held there. The sink's return
    /// value is ignored for this event.
    EmergencyRelease,
    /// A report of this computer's own device that the system did not move the cursor for, while
    /// this computer holds its own cursor (see [`standstill`]). The engine moves the cursor by
    /// `(dx, dy)` through the injector ([`Inject::carry_local_move`]) and takes where it ends up
    /// as the place of a local move, border check included. `drag`: the button the hand holds;
    /// always `None` since the repair ends at a held button (2026-12-23).
    /// `from`: where the move starts, in the coordinates of [`CapturedEvent::Move`], when the
    /// backend knows it better than a reading of the cursor would (the report that came just
    /// before may not have taken effect yet).
    ///
    /// The sink returns `true` when it took the move. Then the backend keeps the report from
    /// the system, so that nothing applies it twice.
    CarryMove { dx: f64, dy: f64, drag: Option<Button>, from: Option<(f64, f64)> },
}

/// Outer edge of a display that blocked a relative move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockedEdge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Result of [`Inject::move_rel_checked`]: final display-local position plus the outer edge
/// the motion pushed against (`None` if the full delta was applied or the edge is shared with
/// another display of the same host).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MoveOutcome {
    pub display_id: u32,
    pub x: f64,
    pub y: f64,
    pub blocked: Option<BlockedEdge>,
}

/// Desired relative position of one display in its host's logical desktop coordinate space
/// (origin `(0, 0)` at the primary display's top-left; `+x` right, `+y` down).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayPosition {
    pub display_id: u32,
    #[serde(alias = "local_x")]
    pub local_x: i32,
    #[serde(alias = "local_y")]
    pub local_y: i32,
}

/// Enumerates and watches the host's attached displays.
pub trait Displays: Send + Sync {
    /// Return all currently active displays in this host's desktop logical coordinate space.
    ///
    /// Each [`DisplayInfo`] uses logical units (DIP on Windows, Quartz points on macOS) with
    /// `(0, 0)` at the top-left of the primary display (`+x` right, `+y` down).
    fn list(&self) -> Vec<DisplayInfo>;

    /// Register a callback invoked whenever displays are added, removed, resized, repositioned,
    /// or change DPI scale.
    ///
    /// Replacing an existing watcher or calling multiple times is backend-defined; callers
    /// should register once per backend instance.
    fn watch(&self, cb: Box<dyn Fn() + Send>);

    fn watch_with_environment(&self, cb: Box<dyn Fn() + Send>, _sink: EnvironmentSink) {
        self.watch(cb);
    }

    /// Apply a new OS display arrangement matching `positions` (logical units, relative to the
    /// primary display at `(0, 0)`).
    ///
    /// Implementations normalize coordinates so the primary display stays at `(0, 0)` and convert
    /// from Seam logical units to native OS units (physical pixels on Windows per-monitor DPI,
    /// Quartz points on macOS).
    fn apply_arrangement(&self, _positions: &[DisplayPosition]) -> Result<()> {
        anyhow::bail!("changing OS display arrangement is not supported on this backend")
    }

    /// Something that can draw a focus cue on this computer's screens, for the calling thread
    /// only. `None` where the system has no safe way to do it.
    fn cue_surface(&self) -> Option<Box<dyn CueSurface>> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum InputBlock {
    System = 1,
    Display = 2,
    Session = 4,
    Desktop = 8,
    Permission = 16,
    Injection = 32,
    Lock = 64,
}

pub type EnvironmentSink = std::sync::Arc<dyn Fn(InputBlock, bool) + Send + Sync>;

/// Captures global mouse and keyboard input on the local host.
pub trait Capture: Send + Sync {
    fn watch_environment(&mut self, _sink: EnvironmentSink) {}

    /// Reset the OS idle timer once after interactive work.
    fn note_activity(&self) {}

    /// Start global input hooks on a dedicated high-priority thread.
    ///
    /// `sink` is called synchronously on the capture thread for every non-Seam input event and
    /// must return quickly (< 1 ms on Windows to avoid `LowLevelHooksTimeout`).
    /// Returning `true` suppresses the event locally; returning `false` passes it through to
    /// the local OS.
    fn start(&mut self, sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>) -> Result<()>;

    /// Toggle cursor grab mode.
    ///
    /// - `grab = true`: hide the local cursor, freeze/dissociate it from the local desktop,
    ///   and continue delivering relative movement deltas via [`CapturedEvent::Move`].
    /// - `grab = false`: restore cursor visibility and normal local pointer motion.
    ///
    /// Implementations must restore the cursor even on panic or process exit.
    fn set_grab(&self, grab: bool);

    /// Stop the capture hooks, release any active grab, and join/terminate the capture thread.
    fn stop(&mut self);

    /// Hand over the rows of `cursor-return.tsv` finished since the last call: one per release
    /// of a grab, saying what the pointer's reports did right after it (see
    /// [`standstill::ReturnRow`]). Polled off the input path about once a second. Backends that
    /// do not watch their releases return nothing.
    fn take_cursor_return_rows(&self) -> Vec<standstill::ReturnRow> {
        Vec::new()
    }

    /// Returns `true` if global input capture hooks/taps are currently running and healthy.
    ///
    /// Implementations must refuse `set_grab(true)` (as a no-op) whenever `is_active()` is `false`.
    fn is_active(&self) -> bool {
        true
    }
}

/// Injects synthetic mouse and keyboard events into the local OS.
/// One entry of the pointer overlay's diagnostic trail. Fixed words and numbers only: no window
/// titles, class names, device names or anything else that describes the user's computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerOverlayEvent {
    /// Wall-clock time of the event, milliseconds since the Unix epoch.
    pub unix_ms: u64,
    /// What happened: `armed`, `disarmed`, `shown`, `hidden`, `raised`, `recreated`, ...
    pub event: &'static str,
    /// Why, as one fixed word.
    pub reason: &'static str,
    /// The OS cursor state read at that moment, where the event had a reading.
    pub os_showing: Option<bool>,
    pub mouse_present: Option<bool>,
    pub has_image: Option<bool>,
    /// A count or code whose meaning depends on the event (attempts, block bits, window band).
    pub n: u32,
}

impl PointerOverlayEvent {
    pub fn now(event: &'static str, reason: &'static str, n: u32) -> Self {
        let unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        Self {
            unix_ms,
            event,
            reason,
            os_showing: None,
            mouse_present: None,
            has_image: None,
            n,
        }
    }
}

pub trait Inject: Send + Sync {
    /// Native backends can report a rejected OS injection independently of link health.
    fn input_ready(&self) -> bool { true }

    fn retry_pending_releases(&self) {}

    /// Arm or disarm the pointer overlay for a computer without a pointing device.
    ///
    /// The engine arms it while this computer holds the Space cursor and a peer could drive it,
    /// and disarms it when the cursor leaves, input is blocked, the last peer goes or the engine
    /// stops. While armed, a backend whose OS does not draw the pointer without a local pointing
    /// device (Windows) draws it itself; on a computer that has one nothing visible changes.
    ///
    /// Called on state changes only, never per motion event. Must not block, must not change any
    /// system setting, and whatever it shows must disappear when the process ends.
    fn set_pointer_overlay_armed(&self, _armed: bool) {}

    /// Hand over what the pointer overlay did since the last call (shown, hidden, raised,
    /// recreated, each with its reason), oldest first. Polled off the input path about once a
    /// second for `pointer-overlay.tsv`. Backends without an overlay return nothing.
    fn take_pointer_overlay_events(&self) -> Vec<PointerOverlayEvent> {
        Vec::new()
    }

    /// Move the cursor by a relative delta `(dx, dy)` in logical units (`+x` right, `+y` down),
    /// respecting the host's display bounds and avoiding double OS pointer acceleration.
    fn move_rel(&self, dx: f64, dy: f64);

    /// Warp the cursor to `(x, y)` in display-local logical coordinates on `display_id`,
    /// where `(0.0, 0.0)` is that display's top-left corner (`+x` right, `+y` down).
    fn move_abs(&self, display_id: u32, x: f64, y: f64);

    /// Place an incoming grant on the named display. Report a known refusal
    /// so the driver can recover without forwarding a click to a parked cursor.
    fn place_entry(&self, display_id: u32, x: f64, y: f64) -> bool {
        self.move_abs(display_id, x, y);
        true
    }

    /// Inject a mouse button press (`down = true`) or release (`down = false`).
    ///
    /// Backends must maintain multi-click state where required by the OS (e.g., macOS
    /// `clickState` counting within ~500 ms and 4 logical units).
    fn button(&self, b: Button, down: bool);

    /// Inject a scroll event.
    ///
    /// - `precise = true`: `(dx, dy)` are pixel/point deltas (smooth trackpad scroll).
    /// - `precise = false`: `(dx, dy)` are notch deltas where `120.0` equals one standard notch.
    fn wheel(&self, dx: f64, dy: f64, precise: bool);

    /// v0.2: inject a scroll that reproduces the source device class. macOS must make
    /// `device == Mouse` look like a real mouse wheel (IsContinuous = 0, line units, no phases)
    /// and `device == Trackpad` look like a trackpad (IsContinuous = 1, pixel units, scroll
    /// and momentum phases). Default: falls back to [`Inject::wheel`].
    fn scroll(&self, ev: seam_proto::ScrollEvent) {
        self.wheel(ev.dx as f64, ev.dy as f64, ev.precise);
    }

    /// v0.2: relative move that also reports where the cursor ended up and whether the move
    /// was blocked by an OUTER edge of this host's display union (the focus host uses this to
    /// decide crossings for injected motion). Default: `move_rel` + `cursor_pos`, never blocked.
    fn move_rel_checked(&self, dx: f64, dy: f64) -> MoveOutcome {
        self.move_rel(dx, dy);
        let (display_id, x, y) = self.cursor_pos();
        MoveOutcome { display_id, x, y, blocked: None }
    }

    /// Move the cursor for a report of this computer's own device
    /// ([`CapturedEvent::CarryMove`]). As [`Inject::move_rel_checked`], except that a button the
    /// hand itself holds (`drag`) makes the move a drag of that button, the modifier keys the
    /// hand holds stay on the event, and the move starts at `from` when that is given.
    fn carry_local_move(
        &self,
        dx: f64,
        dy: f64,
        _drag: Option<Button>,
        _from: Option<(f64, f64)>,
    ) -> MoveOutcome {
        self.move_rel_checked(dx, dy)
    }

    /// Inject a keyboard press (`down = true`) or release (`down = false`) for USB HID
    /// Usage Page `0x07` `usage`.
    ///
    /// Backends track active modifier state internally (e.g., macOS attaches modifier flags to
    /// subsequent events and emits `flagsChanged` for modifier keys).
    fn key(&self, usage: u16, down: bool);

    /// Inject a keyboard auto-repeat press for USB HID Usage Page `0x07` `usage`.
    ///
    /// Backends that mark auto-repeat events explicitly (e.g., macOS `kCGKeyboardEventAutorepeat`)
    /// may override this; the default implementation delegates to [`Inject::key`]`(usage, true)`.
    fn key_repeat(&self, usage: u16) {
        self.key(usage, true);
    }

    /// On while this computer multiplies the input it gets from others ("Input from other
    /// computers" in Settings). Amounts below one unit are then ordinary, so a backend must not
    /// round them away or drop what is left of them after a pause. Off (the default) must
    /// behave exactly as if this method did not exist. Not called per event.
    fn keep_remainders(&self, _on: bool) {}

    /// Lock this computer's screen through the system's own call.
    ///
    /// For systems that reserve their lock shortcut, so that injected keys cannot ask for it
    /// (Windows and Win+L). The default does nothing: where the shortcut can be injected, the
    /// engine presses it instead.
    fn lock_screen(&self) {}

    /// Query the current cursor position as `(display_id, local_x, local_y)` in display-local
    /// logical units relative to the top-left of `display_id`.
    fn cursor_pos(&self) -> (u32, f64, f64);
}

/// Perform one-time process-level OS initialization (e.g. Per-Monitor DPI Awareness v2 on Windows).
///
/// Call once at process startup before creating any windows or querying displays. Safe to call
/// multiple times; subsequent calls are no-ops.
pub fn init_process() {
    #[cfg(windows)]
    {
        windows::init_process();
    }
    #[cfg(target_os = "macos")]
    {
        macos::init_process();
    }
    #[cfg(target_os = "linux")]
    {
        linux::init_process();
    }
}

/// Some backends need a second, tiny process of the same program (on Linux, the one that lets go
/// of held keys when Seam is killed in an X11 session). Every Seam program calls this first thing
/// in `main`: if the process was started as such a helper it does that work and never returns;
/// otherwise this does nothing.
pub fn run_helper_process_if_asked() {
    #[cfg(target_os = "linux")]
    {
        linux::run_helper_process_if_asked();
    }
}

/// Toggle high-resolution OS multimedia timers (`timeBeginPeriod(1)` / `timeEndPeriod(1)` on
/// Windows) while peers are connected to reduce sleep/timer wake-up jitter.
///
/// Idempotent: repeated calls with the same `on` state are no-ops. No-op on platforms that do not
/// require explicit timer resolution control.
pub fn set_high_timer_resolution(on: bool) {
    #[cfg(windows)]
    {
        windows::set_high_timer_resolution(on);
    }
    #[cfg(not(windows))]
    {
        let _ = on;
    }
}

/// Unconditionally restore the OS cursor visibility and release any stale cursor grab/clip left
/// behind by a previous crash or abrupt termination. Harmless when the cursor is already normal.
pub fn heal_cursor() {
    #[cfg(windows)]
    {
        windows::heal_cursor();
    }
    #[cfg(target_os = "macos")]
    {
        macos::heal_cursor();
    }
    #[cfg(target_os = "linux")]
    {
        linux::heal_cursor();
    }
}

/// Construct the platform backend tuple `(Displays, Capture, Inject)` for the current OS.
pub fn backend() -> (Box<dyn Displays>, Box<dyn Capture>, Box<dyn Inject>) {
    #[cfg(windows)]
    {
        windows::backend()
    }
    #[cfg(target_os = "macos")]
    {
        macos::backend()
    }
    #[cfg(target_os = "linux")]
    {
        linux::backend()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        unimplemented!("seam-platform supports Windows, macOS and Linux")
    }
}

/// Query current OS permission status for input capture and injection.
pub fn permissions() -> PermissionStatus {
    #[cfg(windows)]
    {
        windows::permissions()
    }
    #[cfg(target_os = "macos")]
    {
        macos::permissions()
    }
    #[cfg(target_os = "linux")]
    {
        linux::permissions()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        unimplemented!("seam-platform supports Windows, macOS and Linux")
    }
}

/// Trigger OS permission prompts or open the relevant system settings pane when needed.
pub fn request_permissions() {
    #[cfg(windows)]
    {
        windows::request_permissions()
    }
    #[cfg(target_os = "macos")]
    {
        macos::request_permissions()
    }
    #[cfg(target_os = "linux")]
    {
        linux::request_permissions()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        unimplemented!("seam-platform supports Windows, macOS and Linux")
    }
}

/// Trigger a single OS permission prompt (at most once per process) and open its specific
/// System Settings pane.
pub fn request_permission(kind: PermissionKind) {
    #[cfg(windows)]
    {
        windows::request_permission(kind)
    }
    #[cfg(target_os = "macos")]
    {
        macos::request_permission(kind)
    }
    #[cfg(target_os = "linux")]
    {
        linux::request_permission(kind)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = kind;
        unimplemented!("seam-platform supports Windows, macOS and Linux")
    }
}
