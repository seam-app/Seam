//! macOS global input capture via `CGEventTap` on a dedicated high-priority `CFRunLoop` thread.
//!
//! # Scroll Classification & Sign Convention (v0.2)
//!
//! Emits [`CapturedEvent::Scroll`] with device class and gesture/momentum phases decoded from
//! `kCGScrollWheelEventIsContinuous`, `kCGScrollWheelEventScrollPhase`, and
//! `kCGScrollWheelEventMomentumPhase`:
//! - Non-continuous (`IsContinuous == 0`): `PointerDevice::Mouse`, `precise = false`,
//!   `DeltaAxis * 120.0`, no phases.
//! - Continuous with phases (`ScrollPhase != 0 || MomentumPhase != 0`): `PointerDevice::Trackpad`,
//!   `precise = true`, `PointDeltaAxis1/2`, exact phases preserved (including zero-delta
//!   `MayBegin`/`Ended`/`Cancelled` transitions).
//! - Continuous without phases (Magic Mouse / free-spin wheel): `PointerDevice::Mouse`,
//!   `precise = true`, `PointDeltaAxis1/2`.
//!
//! Sign convention matches Windows `WM_MOUSEWHEEL` / `WM_MOUSEHWHEEL` (and W3C scrolling):
//! - `dy > 0`: scroll **up** (matches macOS `+Axis1`).
//! - `dx > 0`: scroll **right** (negated from macOS `+Axis2`, where positive scrolls left).
//!
//! # Long-Lived Grab Robustness (v0.2)
//!
//! In v0.2's single-cursor focus model, non-focus hosts stay in grab (forward) mode for hours.
//! The capture thread's `CFRunLoop` hosts:
//! - A `CGDisplayRegisterReconfigurationCallback` observer (display hotplug / wake / scaling).
//! - `CFNotificationCenter` distributed observers for screen lock/unlock, screensaver stop, and
//!   fast user switching (`com.apple.screenIsUnlocked`, `com.apple.screenIsLocked`,
//!   `com.apple.screensaver.didstop`, `com.apple.sessionDidBecomeActive`).
//! - A 500 ms `CFRunLoopTimer` watchdog (parked at distant future when ungrabbed -> 0% idle CPU)
//!   that re-asserts dissociation, re-parks if drifted, and re-hides if another app unhid the
//!   cursor.
//! - Instant drift detection inside `MouseMoved`/`*Dragged` while grabbed so Mission Control or
//!   app switching breaking dissociation is repaired on the very first motion event.
//!
//! # Lock-Free Hot Path
//!
//! All mutable tap state (`sink`, held-modifier tracking, local pass-through bitset, CapsLock
//! toggle state, emergency bypass, and degraded flag) is owned exclusively by the dedicated
//! capture thread. Cross-thread calls to [`Capture::set_grab`] communicate via lock-free atomics,
//! so no mutex is ever acquired inside the `CGEventTap` callback.

use std::any::Any;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{anyhow, Result};
use objc2_core_foundation::{
    kCFRunLoopCommonModes, CFAbsoluteTimeGetCurrent, CFDictionary, CFMachPort,
    CFNotificationCenter, CFNotificationName, CFNotificationSuspensionBehavior, CFRetained,
    CFRunLoop, CFRunLoopTimer, CFRunLoopTimerContext, CFString,
};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayChangeSummaryFlags, CGDisplayRegisterReconfigurationCallback,
    CGDisplayRemoveReconfigurationCallback, CGError, CGEvent, CGEventField, CGEventFlags,
    CGEventMask, CGEventMouseSubtype, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType, CGMomentumScrollPhase,
    CGMouseButton, CGScrollPhase,
};
use seam_proto::keymap;
use seam_proto::Button;

use super::displays::active_display_rects;
use super::ffi;
use super::logic::{
    cursor_stood_still, decode_mac_scroll, park_display_center, EmergencyBypass, FlagsDecoder,
    LocalPassThroughTracker, PassThroughDecision, CG_FLAG_MASK_ALPHA_SHIFT,
    CG_FLAG_MASK_ALTERNATE, CG_FLAG_MASK_COMMAND, CG_FLAG_MASK_CONTROL, CG_FLAG_MASK_NUMERIC_PAD,
    CG_FLAG_MASK_SHIFT, CG_MOMENTUM_PHASE_BEGIN, CG_MOMENTUM_PHASE_CONTINUE, CG_MOMENTUM_PHASE_END,
    CG_MOMENTUM_PHASE_NONE, CG_MOUSE_SUBTYPE_DEFAULT, CG_SCROLL_PHASE_BEGAN,
    CG_SCROLL_PHASE_CANCELLED, CG_SCROLL_PHASE_CHANGED, CG_SCROLL_PHASE_ENDED,
    CG_SCROLL_PHASE_MAY_BEGIN,
};
use crate::standstill::{self, ReturnRow, ReturnWatch, StandstillRepair, Step, WatchEnd};
use crate::{Capture, CapturedEvent, SEAM_MAGIC};

// Compile-time checks that the portable constants in `macos::logic` match Apple's SDK values.
const _: () = {
    assert!(CG_FLAG_MASK_ALPHA_SHIFT == CGEventFlags::MaskAlphaShift.bits());
    assert!(CG_FLAG_MASK_SHIFT == CGEventFlags::MaskShift.bits());
    assert!(CG_FLAG_MASK_CONTROL == CGEventFlags::MaskControl.bits());
    assert!(CG_FLAG_MASK_ALTERNATE == CGEventFlags::MaskAlternate.bits());
    assert!(CG_FLAG_MASK_COMMAND == CGEventFlags::MaskCommand.bits());
    assert!(CG_FLAG_MASK_NUMERIC_PAD == CGEventFlags::MaskNumericPad.bits());

    assert!(CG_SCROLL_PHASE_BEGAN == CGScrollPhase::Began.0 as i64);
    assert!(CG_SCROLL_PHASE_CHANGED == CGScrollPhase::Changed.0 as i64);
    assert!(CG_SCROLL_PHASE_ENDED == CGScrollPhase::Ended.0 as i64);
    assert!(CG_SCROLL_PHASE_CANCELLED == CGScrollPhase::Cancelled.0 as i64);
    assert!(CG_SCROLL_PHASE_MAY_BEGIN == CGScrollPhase::MayBegin.0 as i64);

    assert!(CG_MOMENTUM_PHASE_NONE == CGMomentumScrollPhase::None.0 as i64);
    assert!(CG_MOMENTUM_PHASE_BEGIN == CGMomentumScrollPhase::Begin.0 as i64);
    assert!(CG_MOMENTUM_PHASE_CONTINUE == CGMomentumScrollPhase::Continue.0 as i64);
    assert!(CG_MOMENTUM_PHASE_END == CGMomentumScrollPhase::End.0 as i64);

    assert!(CG_MOUSE_SUBTYPE_DEFAULT == CGEventMouseSubtype::Default.0 as i64);
};

/// Interval (seconds) for the grab watchdog timer while grabbed.
const GRAB_WATCHDOG_INTERVAL_SECS: f64 = 0.5;
/// Distant-future `CFAbsoluteTime` used to disarm the watchdog timer when ungrabbed (0% idle CPU).
const DISTANT_FUTURE_FIRE_DATE: f64 = 1.0e10;

/// Distributed notification names that may reset macOS cursor hiding or dissociation.
const GRAB_REASSERT_NOTIFICATIONS: [&str; 2] = [
    "com.apple.screensaver.didstop",
    "com.apple.sessionDidBecomeActive",
];

/// Send/Sync wrapper for stopping/waking the capture thread's `CFRunLoop` from `set_grab`/`stop`.
struct SendRunLoop(CFRetained<CFRunLoop>);

// SAFETY: Only used to invoke Apple-documented thread-safe `CFRunLoopStop`/`CFRunLoopWakeUp`
// and drop the retained reference on shutdown.
unsafe impl Send for SendRunLoop {}
// SAFETY: `CFRunLoopStop`/`CFRunLoopWakeUp` are internally synchronized by CoreFoundation.
unsafe impl Sync for SendRunLoop {}

/// Send/Sync wrapper for arming/disarming the capture thread's `CFRunLoopTimer` from `set_grab`.
struct SendRunLoopTimer(CFRetained<CFRunLoopTimer>);

// SAFETY: Apple documents `CFRunLoopTimerSetNextFireDate` as thread-safe on any valid timer.
unsafe impl Send for SendRunLoopTimer {}
unsafe impl Sync for SendRunLoopTimer {}

/// Lock-free state shared between `MacCapture` control methods and the capture thread.
struct SharedControl {
    /// True only while the `CGEventTap` has been created, enabled, and its `CFRunLoop` is live.
    active: AtomicBool,
    /// Whether the engine currently requested grab mode.
    grab_requested: AtomicBool,
    /// Monotonically bumped on every `set_grab(...)` call so the capture thread knows when
    /// the engine has acknowledged or explicitly restarted a grab after an emergency ungrab.
    grab_epoch: AtomicU64,
    /// Set if the tap callback caught a panic; prevents re-grabbing the cursor while degraded.
    degraded: AtomicBool,
    /// The `grab_epoch` of the last `set_grab(false)` that released a grab of our own, for the
    /// standstill repair. Zero: none, or a grab or an emergency release came after it.
    repair_release: AtomicU64,
}

impl SharedControl {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            grab_requested: AtomicBool::new(false),
            grab_epoch: AtomicU64::new(0),
            degraded: AtomicBool::new(false),
            repair_release: AtomicU64::new(0),
        }
    }

    #[inline]
    fn is_healthy_active(&self) -> bool {
        self.active.load(Ordering::Acquire) && !self.degraded.load(Ordering::Acquire)
    }
}

/// Ensures capture is marked inactive and the OS cursor is unconditionally restored whenever the
/// capture thread exits (normally, on startup error, or on unwind).
struct CaptureThreadGuard {
    control: Arc<SharedControl>,
}

impl Drop for CaptureThreadGuard {
    fn drop(&mut self) {
        self.control.active.store(false, Ordering::Release);
        self.control.grab_requested.store(false, Ordering::Release);
        crate::warp::end_gap();
        self.control.grab_epoch.fetch_add(1, Ordering::AcqRel);
        ffi::force_ungrab_os();
    }
}

struct RunningCapture {
    run_loop: SendRunLoop,
    watchdog_timer: Option<SendRunLoopTimer>,
    thread: JoinHandle<()>,
}

/// macOS [`Capture`] implementation backed by `CGEventTapCreate(kCGHIDEventTap)`.
pub struct MacCapture {
    control: Arc<SharedControl>,
    running: Mutex<Option<RunningCapture>>,
}

impl MacCapture {
    pub fn new() -> Self {
        ffi::prepare_suppression();
        crate::warp::native::prepare();
        Self {
            control: Arc::new(SharedControl::new()),
            running: Mutex::new(None),
        }
    }
}

impl Drop for MacCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Most finished rows of `cursor-return.tsv` kept until the engine takes them.
const MAX_RETURN_ROWS: usize = 64;

/// Rows the tap has finished. The tap only ever tries the lock, and drops a row when it is
/// taken or the list is full.
static RETURN_ROWS: Mutex<Vec<ReturnRow>> = Mutex::new(Vec::new());

/// Capture-thread-exclusive callback context (never accessed concurrently -> zero locks).
struct TapContext {
    sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>,
    control: Arc<SharedControl>,
    tap_port: Option<CFRetained<CFMachPort>>,
    watchdog_timer: Option<CFRetained<CFRunLoopTimer>>,
    flags_decoder: FlagsDecoder,
    local_held: LocalPassThroughTracker,
    emergency_bypass: EmergencyBypass,
    degraded: bool,
    /// The hand's last delta while this Mac held its own cursor, and when it was seen. It tells
    /// the park warp's displacement apart from the hand's motion in the event after a crossing.
    last_hand: Option<(f64, f64, u64)>,
    last_report: Option<(u64, std::time::Instant)>,
    /// Focus trace only: where the previous report after a release was located, how long after
    /// the release it came, and which release that was (`grab_epoch`).
    traced_release_report: Option<(f64, f64, u64, u64)>,
    /// A cursor that stands still after a release while the hand moves (`crate::standstill`).
    repair: StandstillRepair,
    /// The release `repair` was last armed for: a value of `SharedControl::repair_release`.
    repair_release: u64,
    /// The displays at that release.
    repair_displays: Vec<standstill::Rect>,
    /// The row of `cursor-return.tsv` for that release, while its watch is open.
    watch: ReturnWatch,
}

impl TapContext {
    #[inline]
    fn is_effectively_grabbed(&mut self) -> bool {
        self.active_grab_epoch().is_some()
    }

    #[inline]
    fn active_grab_epoch(&mut self) -> Option<u64> {
        if !self.control.is_healthy_active() {
            return None;
        }
        let epoch = self.control.grab_epoch.load(Ordering::Acquire);
        if self.emergency_bypass.is_bypassed(epoch) {
            return None;
        }
        self.control.grab_requested.load(Ordering::Acquire).then_some(epoch)
    }

    #[inline]
    fn should_suppress(&mut self, sink_suppress: bool) -> bool {
        let epoch = self.control.grab_epoch.load(Ordering::Acquire);
        self.emergency_bypass.should_suppress(sink_suppress, epoch)
    }

    #[inline]
    fn trigger_emergency_ungrab(&mut self) {
        let epoch = self.control.grab_epoch.load(Ordering::Acquire);
        self.emergency_bypass.trigger(epoch);
        self.control.grab_requested.store(false, Ordering::Release);
        crate::warp::end_gap();
        if let Some(ref timer) = self.watchdog_timer {
            timer.set_next_fire_date(DISTANT_FUTURE_FIRE_DATE);
        }
        self.stop_repair_for_emergency();
        ffi::set_grab_os(false, None);
        crate::warp::native::cancel();
    }

    /// The emergency chord: end the standstill repair and its watch at once, whether a grab
    /// was active or not, and do not arm again for the release that is under way.
    fn stop_repair_for_emergency(&mut self) {
        crate::warp::native::cancel();
        self.control.repair_release.store(0, Ordering::Release);
        self.repair_release = 0;
        self.end_repair(standstill::End::EmergencyRelease);
        self.finish_watch(WatchEnd::EmergencyRelease);
    }

    /// Follow what `MacCapture::set_grab` did since the last pointer event: a release of a grab
    /// of our own arms the standstill repair, a new grab ends it. One load when nothing changed.
    #[inline]
    fn sync_repair(&mut self) {
        let release = self.control.repair_release.load(Ordering::Acquire);
        if release == self.repair_release {
            return;
        }
        self.repair_release = release;
        self.end_repair(standstill::End::NewGrab);
        self.finish_watch(WatchEnd::NewGrab);
        if release == 0 {
            return;
        }
        let Some(ms_after_release) = ffi::ms_since_ungrab(standstill::ARM_MS) else {
            return;
        };
        let released_at = ffi::capture_clock_ms().saturating_sub(ms_after_release);
        self.repair.arm(released_at);
        let unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        self.watch.open(
            released_at,
            unix_ms.saturating_sub(ms_after_release),
            ffi::ms_from_warp_to_ungrab(),
            Some(ffi::local_events_suppression_cleared()),
        );
        self.repair_displays.clear();
        self.repair_displays.extend(
            active_display_rects()
                .iter()
                .map(|d| standstill::Rect { x: d.x, y: d.y, w: d.w, h: d.h }),
        );
        if any_mouse_button_held() {
            // Released in the middle of a drag: the cursor may be pinned by a program.
            self.button_ends_repair();
        }
    }

    /// A mouse button is held: it went down, or a report of the hand is a drag. The repair is
    /// over until the next release, and the row counts nothing as standing from here on.
    #[inline]
    fn button_ends_repair(&mut self) {
        crate::warp::native::cancel();
        if self.repair.is_armed() || self.watch.is_open() {
            self.repair.on_button();
            self.watch.on_button();
            self.trace_repair_end();
        }
    }

    /// Close the row of the last release and leave it for the engine, without waiting.
    fn finish_watch(&mut self, how: WatchEnd) {
        if !self.watch.is_open() {
            return;
        }
        let Some(row) = self.watch.finish(how, ffi::capture_clock_ms(), &self.repair) else {
            return;
        };
        if let Ok(mut rows) = RETURN_ROWS.try_lock() {
            if rows.len() < MAX_RETURN_ROWS {
                rows.push(row);
            }
        }
    }

    fn end_repair(&mut self, why: standstill::End) {
        self.repair.end(why);
        self.trace_repair_end();
    }

    fn trace_repair_end(&mut self) {
        if let Some(why) = self.repair.take_end() {
            if crate::trace_focus_enabled() {
                // `followed` with `carried` 0 and no "recognised" line before it: the cursor
                // never stood still after this release.
                tracing::info!(
                    target: "seam_focus",
                    grab_epoch = self.repair_release,
                    why = why.as_str(),
                    carried = self.repair.carried(),
                    "macos standstill repair ended"
                );
            }
        }
    }

    /// A pointer event of our own went by: the entry placement, or a move of the injector.
    #[inline]
    fn note_own_pointer_event(&mut self, event_type: CGEventType, event: &CGEvent, tagged: bool) {
        if !matches!(
            event_type,
            CGEventType::MouseMoved
                | CGEventType::LeftMouseDragged
                | CGEventType::RightMouseDragged
                | CGEventType::OtherMouseDragged
        ) {
            return;
        }
        crate::warp::crossing::PLACEMENT.own_from_tap(tagged);
        self.sync_repair();
        if tagged && crate::warp::native::active() && event_type == CGEventType::MouseMoved {
            let loc = CGEvent::location(Some(event));
            // A jump placement need not have released a grab, so the repair
            // may not have checked for an already-held button.
            if crate::warp::native::own((loc.x, loc.y), ffi::capture_clock_ms(), CGEvent::timestamp(Some(event)))
                && !self.repair.is_armed() && any_mouse_button_held() {
                crate::warp::native::cancel();
            }
        }
        if self.repair.is_armed() || self.watch.is_open() {
            let loc = CGEvent::location(Some(event));
            self.repair.on_own_move((loc.x, loc.y));
            self.watch.on_own_move((loc.x, loc.y), ffi::capture_clock_ms());
        }
    }

    /// One report of the hand while this Mac holds its own cursor and the repair is armed.
    /// Returns what is left for the caller to do: [`Step::Carry`], [`Step::CatchUp`] or nothing.
    fn repair_step(&mut self, loc: (f64, f64), dx: f64, dy: f64) -> Step {
        let step = self.repair.on_hand_report(loc, dx, dy, &self.repair_displays, ffi::capture_clock_ms());
        let step = match step {
            Step::Reassociate => {
                // A hidden cursor so soon after our release is another program's: a game or a
                // drawing program that holds the cursor itself. Leave it alone for good.
                let cursor_visible = ffi::cursor_is_visible();
                let reassociated = cursor_visible && ffi::reassociate_after_release();
                self.watch.note_recognition(cursor_visible, reassociated);
                if crate::trace_focus_enabled() {
                    // The hand moved and the last reports all had this one location.
                    tracing::info!(
                        target: "seam_focus",
                        grab_epoch = self.repair_release,
                        loc_x = loc.0,
                        loc_y = loc.1,
                        dx,
                        dy,
                        ms_after_release = ffi::ms_since_ungrab(u64::MAX),
                        cursor_visible,
                        reassociated,
                        "macos standstill recognised"
                    );
                }
                if !reassociated {
                    self.repair.end(standstill::End::Refused);
                }
                Step::Pass
            }
            Step::Carry { .. } | Step::CatchUp { .. } if !ffi::cursor_is_visible() => {
                // Hidden since the standstill was recognised: another program holds the cursor
                // now. Asked before every move of ours, which only happens while the fault
                // lasts; a healthy return never gets here. After `CatchUp` the repair is over
                // already and this only drops the move.
                self.watch.note_hidden_cursor();
                self.repair.end(standstill::End::Refused);
                if crate::trace_focus_enabled() {
                    tracing::info!(
                        target: "seam_focus",
                        grab_epoch = self.repair_release,
                        "macos standstill repair found the cursor hidden"
                    );
                }
                Step::Pass
            }
            other => other,
        };
        self.trace_repair_end();
        step
    }

    /// Hand a move to the engine that the injector makes for the hand. `true`: taken.
    /// Never for a drag: a held button ends the repair before any step comes out of it.
    ///
    /// `catch_up`: the system moved the cursor for the report at this place, and the move goes
    /// on from there. The injector must not read the cursor for it: the report is still in
    /// the tap and may not have taken effect.
    fn carry(&mut self, dx: f64, dy: f64, catch_up: Option<(f64, f64)>) -> bool {
        let taken = (self.sink)(CapturedEvent::CarryMove { dx, dy, drag: None, from: catch_up });
        let catch_up = catch_up.is_some();
        if crate::trace_focus_enabled() {
            // `catch_up`: the system moves the cursor again; this is what stood before it.
            tracing::info!(
                target: "seam_focus",
                grab_epoch = self.repair_release,
                dx,
                dy,
                catch_up,
                taken,
                "macos standstill carry"
            );
        }
        if !taken {
            self.end_repair(standstill::End::Refused);
        }
        taken
    }

    #[inline]
    fn reconcile_emergency_bypass(&mut self) {
        let epoch = self.control.grab_epoch.load(Ordering::Acquire);
        let _ = self.emergency_bypass.is_bypassed(epoch);
    }
}

/// How long after a release the focus trace lists this computer's own pointer reports. Long
/// enough to show the end of a cursor that stands still while the hand moves: the suppression
/// interval of macOS is 250 ms.
const RELEASE_TRACE_MS: u64 = 1000;

const fn event_mask_bit(ty: CGEventType) -> CGEventMask {
    1u64 << (ty.0 as u64)
}

const CAPTURE_EVENT_MASK: CGEventMask = event_mask_bit(CGEventType::LeftMouseDown)
    | event_mask_bit(CGEventType::LeftMouseUp)
    | event_mask_bit(CGEventType::RightMouseDown)
    | event_mask_bit(CGEventType::RightMouseUp)
    | event_mask_bit(CGEventType::MouseMoved)
    | event_mask_bit(CGEventType::LeftMouseDragged)
    | event_mask_bit(CGEventType::RightMouseDragged)
    | event_mask_bit(CGEventType::OtherMouseDown)
    | event_mask_bit(CGEventType::OtherMouseUp)
    | event_mask_bit(CGEventType::OtherMouseDragged)
    | event_mask_bit(CGEventType::ScrollWheel)
    | event_mask_bit(CGEventType::KeyDown)
    | event_mask_bit(CGEventType::KeyUp)
    | event_mask_bit(CGEventType::FlagsChanged);

#[inline]
fn current_park_point() -> Option<(f64, f64)> {
    let rects = active_display_rects();
    park_display_center(&rects, ffi::cursor_location())
}

impl Capture for MacCapture {
    fn note_activity(&self) { super::power::note_activity(); }

    fn start(&mut self, sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>) -> Result<()> {
        let mut guard = self
            .running
            .lock()
            .map_err(|_| anyhow!("MacCapture mutex poisoned"))?;
        if guard.is_some() {
            return Err(anyhow!("MacCapture is already running"));
        }

        // Ensure panic and process-exit cursor restore guards are installed up front, and never
        // start with stale grab state.
        ffi::install_grab_restore_guards();
        // Room for every row the tap may add, so that the tap never has to make any.
        RETURN_ROWS.lock().unwrap_or_else(|e| e.into_inner()).reserve(MAX_RETURN_ROWS);
        self.control.active.store(false, Ordering::Release);
        self.control.grab_requested.store(false, Ordering::Release);
        crate::warp::end_gap();
        self.control.degraded.store(false, Ordering::Release);

        let control = Arc::clone(&self.control);
        let (ready_tx, ready_rx) =
            mpsc::sync_channel::<Result<(SendRunLoop, Option<SendRunLoopTimer>)>>(1);

        let thread = thread::Builder::new()
            .name("seam-mac-capture".into())
            .spawn(move || {
                let _thread_guard = CaptureThreadGuard {
                    control: Arc::clone(&control),
                };

                // Elevate capture thread to User-Interactive QoS (P-cores on Apple Silicon).
                ffi::set_current_thread_user_interactive_qos();

                let Some(run_loop) = CFRunLoop::current() else {
                    let _ = ready_tx.send(Err(anyhow!("CFRunLoopGetCurrent returned NULL")));
                    return;
                };

                let initial_flags =
                    CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState);
                let flags_decoder = FlagsDecoder::new(initial_flags.bits());
                let mut local_held = LocalPassThroughTracker::new();
                local_held.seed_modifiers(flags_decoder.held_mask());
                for (cg_btn, btn) in [
                    (CGMouseButton::Left, Button::Left),
                    (CGMouseButton::Right, Button::Right),
                    (CGMouseButton::Center, Button::Middle),
                    (CGMouseButton(3), Button::Back),
                    (CGMouseButton(4), Button::Forward),
                ] {
                    if CGEventSource::button_state(CGEventSourceStateID::HIDSystemState, cg_btn) {
                        local_held.set_button(btn, true);
                    }
                }

                let mut ctx = Box::new(TapContext {
                    sink,
                    control,
                    tap_port: None,
                    watchdog_timer: None,
                    flags_decoder,
                    local_held,
                    emergency_bypass: EmergencyBypass::new(),
                    degraded: false,
                    last_hand: None,
                    last_report: None,
                    traced_release_report: None,
                    repair: StandstillRepair::new(),
                    repair_release: 0,
                    repair_displays: Vec::new(),
                    watch: ReturnWatch::new(),
                });

                let ctx_ptr: *mut TapContext = &mut *ctx;
                // SAFETY: `event_tap_callback` matches `CGEventTapCallBack` (with nullable
                // `*mut CGEvent` for tap-disabled notifications), and `ctx_ptr` points to the
                // heap-allocated `Box<TapContext>` that stays live on this thread until AFTER the
                // tap, timer, and system observers are removed/invalidated below.
                // `CGEventTapCreate` follows the CoreFoundation Create rule (+1 retain on non-null).
                let tap_port = unsafe {
                    cg_event_tap_create_nullable(
                        CGEventTapLocation::HIDEventTap,
                        CGEventTapPlacement::HeadInsertEventTap,
                        CGEventTapOptions::Default,
                        CAPTURE_EVENT_MASK,
                        event_tap_callback,
                        ctx_ptr.cast::<c_void>(),
                    )
                    .map(|raw| CFRetained::from_raw(raw))
                };

                let Some(tap_port) = tap_port else {
                    let _ = ready_tx.send(Err(anyhow!(
                        "CGEventTapCreate(kCGHIDEventTap) returned NULL; grant Accessibility and Input Monitoring permissions in System Settings -> Privacy & Security and restart the app"
                    )));
                    return;
                };

                let Some(run_loop_source) =
                    CFMachPort::new_run_loop_source(None, Some(&tap_port), 0)
                else {
                    tap_port.invalidate();
                    let _ = ready_tx
                        .send(Err(anyhow!("CFMachPortCreateRunLoopSource returned NULL")));
                    return;
                };

                ctx.tap_port = Some(tap_port.clone());

                // 1. Register long-lived grab watchdog timer (always starts disarmed until an
                //    active capture explicitly enters grab mode).
                let initial_fire = DISTANT_FUTURE_FIRE_DATE;
                let mut timer_ctx = CFRunLoopTimerContext {
                    version: 0,
                    info: ctx_ptr.cast::<c_void>(),
                    retain: None,
                    release: None,
                    copyDescription: None,
                };
                // SAFETY: `timer_ctx` is a valid version-0 `CFRunLoopTimerContext` whose `info`
                // stays live until after `timer.invalidate()` below.
                let watchdog_timer = unsafe {
                    CFRunLoopTimer::new(
                        None,
                        initial_fire,
                        GRAB_WATCHDOG_INTERVAL_SECS,
                        0,
                        0,
                        Some(grab_watchdog_timer_callback),
                        &mut timer_ctx,
                    )
                };
                if let Some(ref timer) = watchdog_timer {
                    ctx.watchdog_timer = Some(timer.clone());
                    // SAFETY: `kCFRunLoopCommonModes` is an immutable CoreFoundation static.
                    run_loop.add_timer(Some(timer), unsafe { kCFRunLoopCommonModes });
                }

                // 2. Register display reconfiguration callback to re-assert long-lived grab on
                //    monitor hotplug, resolution change, or wake from display sleep.
                // SAFETY: `ctx_ptr` stays live until after `CGDisplayRemoveReconfigurationCallback`.
                let reconfig_registered = unsafe {
                    CGDisplayRegisterReconfigurationCallback(
                        Some(grab_display_reconfig_callback),
                        ctx_ptr.cast::<c_void>(),
                    ) == CGError::Success
                };

                // 3. Register distributed notifications for screen lock/unlock, screensaver stop,
                //    and fast user switching on this thread's `CFRunLoop`.
                let dist_center = CFNotificationCenter::distributed_center();
                if let Some(ref center) = dist_center {
                    for name_str in GRAB_REASSERT_NOTIFICATIONS {
                        let name = CFString::from_static_str(name_str);
                        // SAFETY: `ctx_ptr` stays live until after `center.remove_observer` below.
                        unsafe {
                            center.add_observer(
                                ctx_ptr.cast::<c_void>(),
                                Some(grab_distributed_notification_callback),
                                Some(&name),
                                ptr::null(),
                                CFNotificationSuspensionBehavior::Coalesce,
                            );
                        }
                    }
                }

                // SAFETY: `kCFRunLoopCommonModes` is an immutable CoreFoundation static.
                run_loop.add_source(Some(&run_loop_source), unsafe { kCFRunLoopCommonModes });
                CGEvent::tap_enable(&tap_port, true);

                // Mark capture active only once the tap is created, attached to the run loop, and
                // enabled.
                ctx.control.active.store(true, Ordering::Release);

                let _ = ready_tx.send(Ok((
                    SendRunLoop(run_loop.clone()),
                    watchdog_timer.as_ref().cloned().map(SendRunLoopTimer),
                )));

                // Block processing input events until `MacCapture::stop()` stops this run loop.
                CFRunLoop::run();

                // Teardown strictly in reverse order before `ctx` drops:
                // 1. Remove distributed notification observers & display reconfig callback.
                if let Some(ref center) = dist_center {
                    // SAFETY: `ctx_ptr` matches the observer pointer registered above; `name = None`
                    // removes all notifications registered for this observer.
                    unsafe {
                        center.remove_observer(ctx_ptr.cast::<c_void>(), None, ptr::null());
                    }
                }
                if reconfig_registered {
                    // SAFETY: Unregister exact `(callback, user_info)` pair registered above.
                    let _ = unsafe {
                        CGDisplayRemoveReconfigurationCallback(
                            Some(grab_display_reconfig_callback),
                            ctx_ptr.cast::<c_void>(),
                        )
                    };
                }
                // 2. Remove & invalidate watchdog timer.
                if let Some(ref timer) = watchdog_timer {
                    // SAFETY: `kCFRunLoopCommonModes` is an immutable CoreFoundation static.
                    run_loop.remove_timer(Some(timer), unsafe { kCFRunLoopCommonModes });
                    timer.invalidate();
                }
                ctx.watchdog_timer = None;

                // 3. Disable tap, remove run loop source, and invalidate mach port so no further
                //    callbacks can ever fire.
                CGEvent::tap_enable(&tap_port, false);
                // SAFETY: `kCFRunLoopCommonModes` is an immutable CoreFoundation static.
                run_loop.remove_source(Some(&run_loop_source), unsafe { kCFRunLoopCommonModes });
                run_loop_source.invalidate();
                tap_port.invalidate();
                ctx.tap_port = None;
                drop(ctx);
            })
            .map_err(|e| anyhow!("failed to spawn macOS capture thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok((run_loop, watchdog_timer))) => {
                *guard = Some(RunningCapture {
                    run_loop,
                    watchdog_timer,
                    thread,
                });
                Ok(())
            }
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("macOS capture thread exited before initializing tap"))
            }
        }
    }

    fn set_grab(&self, grab: bool) {
        if grab {
            if !self.control.is_healthy_active() {
                tracing::warn!(
                    "Refusing MacCapture::set_grab(true): event tap is not active or is degraded"
                );
                return;
            }
            let guard = match self.running.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            let Some(ref running) = *guard else {
                tracing::warn!(
                    "Refusing MacCapture::set_grab(true): capture thread is not running"
                );
                return;
            };
            if !self.control.is_healthy_active() {
                return;
            }

            self.control.grab_requested.store(true, Ordering::Release);
            self.control.repair_release.store(0, Ordering::Release);
            let grab_epoch = self.control.grab_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            crate::warp::begin_gap(grab_epoch);

            let park_pt = current_park_point();
            if crate::trace_focus_enabled() {
                tracing::info!(
                    target: "seam_focus",
                    grab = true,
                    grab_epoch,
                    park_x = park_pt.map(|p| p.0),
                    park_y = park_pt.map(|p| p.1),
                    "macos capture set_grab"
                );
            }
            ffi::set_grab_os(true, park_pt);

            if let Some(ref timer) = running.watchdog_timer {
                timer
                    .0
                    .set_next_fire_date(CFAbsoluteTimeGetCurrent() + GRAB_WATCHDOG_INTERVAL_SECS);
                running.run_loop.0.wake_up();
            }
            return;
        }

        // Ungrabbing must always restore OS cursor visibility & association even if inactive or
        // degraded.
        self.control.grab_requested.store(false, Ordering::Release);
        crate::warp::end_gap();
        let grab_epoch = self.control.grab_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let released = ffi::set_grab_os(false, None);
        if crate::trace_focus_enabled() {
            // `ms_after_park_warp` under 250: the release fell inside the time in which macOS
            // keeps the mouse apart from the cursor after a warp, unless that was cleared.
            tracing::info!(
                target: "seam_focus",
                grab = false,
                grab_epoch,
                released,
                ms_after_park_warp = released.then(ffi::ms_from_warp_to_ungrab).flatten(),
                suppression_cleared = ffi::local_events_suppression_cleared(),
                "macos capture set_grab"
            );
        }

        // Disarm the capture thread's grab watchdog timer if running.
        if let Ok(guard) = self.running.lock() {
            // Only a release of a grab of our own arms the standstill repair. Under the lock
            // a grab writes it under, and not when a grab was asked for meanwhile.
            if released && !self.control.grab_requested.load(Ordering::Acquire) {
                self.control.repair_release.store(grab_epoch, Ordering::Release);
            }
            if let Some(ref running) = *guard {
                if let Some(ref timer) = running.watchdog_timer {
                    timer.0.set_next_fire_date(DISTANT_FUTURE_FIRE_DATE);
                    running.run_loop.0.wake_up();
                }
            }
        }
    }

    fn take_cursor_return_rows(&self) -> Vec<ReturnRow> {
        let mut rows = RETURN_ROWS.lock().unwrap_or_else(|e| e.into_inner());
        if rows.is_empty() {
            return Vec::new();
        }
        rows.drain(..).collect()
    }

    fn stop(&mut self) {
        self.control.active.store(false, Ordering::Release);
        // Always release any active cursor grab before tearing down the tap.
        self.set_grab(false);
        crate::warp::native::cancel();

        let running = match self.running.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };

        if let Some(RunningCapture {
            run_loop,
            watchdog_timer: _,
            thread,
        }) = running
        {
            run_loop.0.stop();
            run_loop.0.wake_up();
            let _ = thread.join();
        }

        // Final safety guarantee: never leave the macOS cursor hidden/dissociated after stop().
        ffi::force_ungrab_os();
    }

    fn is_active(&self) -> bool {
        self.control.is_healthy_active()
            && self
                .running
                .lock()
                .map(|guard| guard.is_some())
                .unwrap_or(false)
    }
}

/// Periodic `CFRunLoopTimer` callback that keeps long-lived grabs hidden and dissociated.
unsafe extern "C-unwind" fn grab_watchdog_timer_callback(
    _timer: *mut CFRunLoopTimer,
    info: *mut c_void,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if info.is_null() {
            return;
        }
        // SAFETY: `info` points to the capture thread's live `TapContext`.
        let ctx = unsafe { &mut *info.cast::<TapContext>() };
        if ctx.degraded || !ctx.is_effectively_grabbed() {
            if let Some(ref timer) = ctx.watchdog_timer {
                timer.set_next_fire_date(DISTANT_FUTURE_FIRE_DATE);
            }
            return;
        }
        ffi::watchdog_reassert_grab(current_park_point());
    }));
}

/// CoreGraphics display reconfiguration callback on the capture thread: re-asserts long-lived
/// grab and re-centers the park point when displays change or wake from sleep.
unsafe extern "C-unwind" fn grab_display_reconfig_callback(
    _display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    user_info: *mut c_void,
) {
    if flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag) || user_info.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user_info` points to the capture thread's live `TapContext`.
        let ctx = unsafe { &mut *user_info.cast::<TapContext>() };
        if !ctx.degraded && ctx.is_effectively_grabbed() {
            tracing::debug!("Display reconfigured while grabbed; re-asserting macOS grab");
            ffi::reassert_grab_on_system_event(current_park_point());
        }
    }));
}

/// `CFNotificationCenter` distributed notification callback (screen lock/unlock, screensaver
/// stop, fast user switching): re-asserts long-lived grab when active.
unsafe extern "C-unwind" fn grab_distributed_notification_callback(
    _center: *mut CFNotificationCenter,
    observer: *mut c_void,
    _name: *const CFNotificationName,
    _object: *const c_void,
    _user_info: *const CFDictionary,
) {
    if observer.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `observer` points to the capture thread's live `TapContext`.
        let ctx = unsafe { &mut *observer.cast::<TapContext>() };
        if !ctx.degraded && ctx.is_effectively_grabbed() {
            tracing::debug!("System session/lock notification while grabbed; re-asserting macOS grab");
            ffi::reassert_grab_on_system_event(current_park_point());
        }
    }));
}

/// Raw `CGEventTapCreate` declaration using a nullable `*mut CGEvent` in the callback signature.
///
/// Upstream `objc2-core-graphics` types the callback's event parameter as `NonNull<CGEvent>` due
/// to Apple's header nullability annotations, but WindowServer passes `NULL` when delivering
/// `kCGEventTapDisabledByTimeout` or `kCGEventTapDisabledByUserInput`. Using `*mut CGEvent`
/// avoids Rust `NonNull` UB on tap-disabled notifications.
type NullableCGEventTapCallBack = unsafe extern "C-unwind" fn(
    CGEventTapProxy,
    CGEventType,
    *mut CGEvent,
    *mut c_void,
) -> *mut CGEvent;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C-unwind" {
    #[link_name = "CGEventTapCreate"]
    fn cg_event_tap_create_nullable(
        tap: CGEventTapLocation,
        place: CGEventTapPlacement,
        options: CGEventTapOptions,
        events_of_interest: CGEventMask,
        callback: NullableCGEventTapCallBack,
        user_info: *mut c_void,
    ) -> Option<NonNull<CFMachPort>>;
}

fn panic_payload_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    }
}

/// CoreGraphics `CGEventTap` callback running on the dedicated user-interactive capture thread.
///
/// All Rust logic executes inside `catch_unwind` so a panic in the sink can never unwind through
/// CoreGraphics. On panic, cursor association and visibility are immediately restored, capture is
/// marked degraded so subsequent events pass through untouched, and the triggering event passes
/// through locally.
unsafe extern "C-unwind" fn event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: CGEventType,
    event_ptr: *mut CGEvent,
    user_info: *mut c_void,
) -> *mut CGEvent {
    if user_info.is_null() {
        return event_ptr;
    }

    // SAFETY: `user_info` points to the capture thread's live `TapContext`, which is accessed
    // exclusively from this single `CFRunLoop` thread and outlives the event tap.
    let ctx = unsafe { &mut *user_info.cast::<TapContext>() };

    // Once capture has degraded after a panic, pass every subsequent event through untouched.
    // (For `TapDisabled*` administrative notifications `event_ptr` is NULL, which macOS expects back.)
    if ctx.degraded {
        return event_ptr;
    }

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let start = matches!(event_type, CGEventType::MouseMoved | CGEventType::LeftMouseDragged
            | CGEventType::RightMouseDragged | CGEventType::OtherMouseDragged)
            .then(std::time::Instant::now);
        let mut measured = None;
        let result = handle_tap_event(ctx, event_type, event_ptr, start, &mut measured);
        // Only a grabbed, external move is timed, including a filtered drop.
        if let Some(at) = measured {
            crate::warp::TAP.callback(at.elapsed().as_micros() as u64);
        }
        result
    }));

    match outcome {
        Ok(ret) => ret,
        Err(payload) => {
            ctx.degraded = true;
            ctx.control.active.store(false, Ordering::Release);
            ctx.control.degraded.store(true, Ordering::Release);
            ctx.control.grab_requested.store(false, Ordering::Release);
            crate::warp::end_gap();
            if let Some(ref timer) = ctx.watchdog_timer {
                timer.set_next_fire_date(DISTANT_FUTURE_FIRE_DATE);
            }
            ffi::force_ungrab_os();
            let _ = catch_unwind(AssertUnwindSafe(|| {
                tracing::error!(
                    panic = panic_payload_message(payload.as_ref()),
                    "Panic inside macOS CGEventTap callback; forced local ungrab and marked capture degraded"
                );
            }));
            event_ptr
        }
    }
}

/// Whether a mouse button is down, on this Mac's own devices or in its session (asked once per
/// release). A button that went down while the devices were grabbed is known to the first only.
fn any_mouse_button_held() -> bool {
    [CGEventSourceStateID::HIDSystemState, CGEventSourceStateID::CombinedSessionState]
        .into_iter()
        .any(|state| {
            [CGMouseButton::Left, CGMouseButton::Right, CGMouseButton::Center, CGMouseButton(3), CGMouseButton(4)]
                .into_iter()
                .any(|button| CGEventSource::button_state(state, button))
        })
}

fn handle_tap_event(
    ctx: &mut TapContext,
    event_type: CGEventType,
    event_ptr: *mut CGEvent,
    start: Option<std::time::Instant>,
    measured: &mut Option<std::time::Instant>,
) -> *mut CGEvent {
    // Handle macOS tap-disabled notifications by re-enabling immediately.
    // Note: macOS passes `event_ptr == NULL` for these administrative notifications, and expects
    // `NULL` back.
    if event_type == CGEventType::TapDisabledByTimeout
        || event_type == CGEventType::TapDisabledByUserInput
    {
        crate::warp::crossing::PLACEMENT.invalidate();
        crate::warp::native::cancel();
        if let Some(ref tap) = ctx.tap_port {
            CGEvent::tap_enable(tap, true);
        }
        let live_flags = CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState);
        ctx.flags_decoder.resync_from_flags(live_flags.bits());
        if ctx.is_effectively_grabbed() {
            ffi::reassert_grab_on_system_event(current_park_point());
        }
        tracing::warn!(?event_type, "macOS CGEventTap was disabled; re-enabled");
        return ptr::null_mut();
    }

    let Some(event_nn) = NonNull::new(event_ptr) else {
        return ptr::null_mut();
    };
    // SAFETY: `event_nn` is a valid non-null `CGEvent` reference for the duration of this callback.
    let event: &CGEvent = unsafe { event_nn.as_ref() };

    // Ignore Seam's own injected/synthetic events (by SEAM_MAGIC or our own PID) to prevent
    // feedback loops or self-warps from being captured as local user input.
    if CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUserData)
        == i64::from(SEAM_MAGIC)
    {
        ctx.note_own_pointer_event(event_type, event, true);
        return event_ptr;
    }
    let src_pid =
        CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUnixProcessID);
    if src_pid != 0 && src_pid == i64::from(std::process::id()) {
        ctx.note_own_pointer_event(event_type, event, false);
        return event_ptr;
    }

    // Emergency escape hatch: Ctrl+Option(Alt)+Shift+Esc ungrabs locally inside the tap thread
    // even if the daemon/engine is stuck in Remote mode, and delivers `EmergencyRelease` so a
    // healthy engine transitions back to Local and releases all remote-held keys/buttons.
    if event_type == CGEventType::KeyDown {
        let keycode =
            CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode) as u16;
        let flags_bits = CGEvent::flags(Some(event)).bits();
        if ctx.flags_decoder.is_emergency_hotkey(keycode, flags_bits) {
            // Whatever else the chord does: from this key on Seam moves no cursor on its own.
            // The repair runs while this Mac is NOT grabbed, so this cannot wait for the
            // check below.
            ctx.stop_repair_for_emergency();
            let was_grabbed =
                ctx.control.grab_requested.load(Ordering::Acquire) || ffi::is_grab_active();
            if was_grabbed {
                tracing::warn!(
                    "Emergency hotkey Ctrl+Option+Shift+Esc detected in macOS tap; forcing local ungrab"
                );
                ctx.trigger_emergency_ungrab();
                // Deliver `EmergencyRelease` unconditionally (return value ignored per trait contract).
                let _ = (ctx.sink)(CapturedEvent::EmergencyRelease);
                // Clear emergency bypass if the engine acknowledged via `set_grab(false)` so
                // subsequent crossings work cleanly.
                ctx.reconcile_emergency_bypass();
                // Swallow the Esc KeyDown so it doesn't dismiss a local dialog.
                return ptr::null_mut();
            }
        }
    }

    let grab_epoch = ctx.active_grab_epoch();
    let grabbed = grab_epoch.is_some();
    if !grabbed {
        ctx.local_held.clear_grabbed_keys();
    }

    let suppress = match event_type {
        CGEventType::MouseMoved
        | CGEventType::LeftMouseDragged
        | CGEventType::RightMouseDragged
        | CGEventType::OtherMouseDragged => {
            let loc = CGEvent::location(Some(event));
            let dx = CGEvent::double_value_field(Some(event), CGEventField::MouseEventDeltaX);
            let dy = CGEvent::double_value_field(Some(event), CGEventField::MouseEventDeltaY);
            crate::warp::crossing::PLACEMENT.hand(dx, dy);
            let raw = (dx, dy);
            let mut repair = Step::Pass;
            let (dx, dy) = if let Some(epoch) = grab_epoch {
                // The event after the park warp carries the warp's displacement on top of the
                // hand's motion. Only the hand's part may reach the other computer.
                if let Some(at) = start { crate::warp::grabbed_move(epoch, at); }
                let gap_us = start.map_or(0, |at| super::logic::report_gap_us(ctx.last_report, epoch, at));
                *measured = start;
                ctx.last_report = start.map(|at| (epoch, at));
                let Some(hand) =
                    ffi::filter_grabbed_move(loc.x, loc.y, dx, dy, ctx.last_hand.take(), gap_us)
                else {
                    return ptr::null_mut();
                };
                if let Some(max_gap_ms) = ffi::longest_pause_after_park_ms() {
                    if crate::trace_focus_enabled() {
                        tracing::info!(
                            target: "seam_focus",
                            max_gap_ms,
                            "macos capture longest pause after park"
                        );
                    }
                }
                ffi::check_and_reassert_grab_drift(loc.x, loc.y, current_park_point);
                if ctx.watch.is_open() {
                    // A new grab: the row of the release before it is complete.
                    ctx.sync_repair();
                }
                hand
            } else {
                ctx.last_report = None;
                let at_ms = ffi::capture_clock_ms();
                if crate::trace_focus_enabled() {
                    // The reports of the first moments after the cursor came home: where the
                    // system has the cursor, and what the report says the hand did.
                    if let Some(ms_after_release) = ffi::ms_since_ungrab(RELEASE_TRACE_MS) {
                        // The report before this one, if it belongs to the same release: two
                        // releases can be less than the trace window apart.
                        let release = ctx.control.grab_epoch.load(Ordering::Acquire);
                        let previous = ctx
                            .traced_release_report
                            .filter(|(_, _, _, of)| *of == release);
                        ctx.traced_release_report =
                            Some((loc.x, loc.y, ms_after_release, release));
                        // `stood_still`: the hand moved and the cursor did not follow. `gap_ms`
                        // near 250 while the hand kept moving: the reports were held back.
                        tracing::info!(
                            target: "seam_focus",
                            loc_x = loc.x,
                            loc_y = loc.y,
                            dx,
                            dy,
                            ms_after_release,
                            gap_ms = previous.map(|(_, _, at, _)| ms_after_release.saturating_sub(at)),
                            stood_still = previous.map(|(px, py, _, _)| {
                                cursor_stood_still((px, py), (loc.x, loc.y), dx, dy)
                            }),
                            "macos capture move after release"
                        );
                    } else {
                        ctx.traced_release_report = None;
                    }
                }
                ctx.sync_repair();
                let drag = event_type != CGEventType::MouseMoved;
                let (dx, dy) = if drag {
                    if ctx.watch.is_open() {
                        ctx.button_ends_repair();
                    } else {
                        crate::warp::native::cancel();
                    }
                    raw
                } else {
                    crate::warp::native::hand((loc.x, loc.y), raw, at_ms, || {
                        CGEvent::timestamp(Some(event))
                    })
                };
                let only_jump = raw != (dx, dy) && (dx, dy) == (0., 0.);
                if !only_jump {
                    ctx.last_hand = Some((dx, dy, at_ms));
                }
                if ctx.watch.is_open() {
                    let now_ms = ffi::capture_clock_ms();
                    ctx.watch.on_hand_report((loc.x, loc.y), raw.0, raw.1, &ctx.repair_displays, now_ms);
                    if !only_jump && !drag && ctx.repair.is_armed() {
                        repair = ctx.repair_step((loc.x, loc.y), dx, dy);
                    }
                    if ctx.watch.is_due(now_ms, ctx.repair.is_armed()) {
                        ctx.finish_watch(WatchEnd::Time);
                    }
                }
                if only_jump {
                    (ctx.sink)(CapturedEvent::ReturnJump);
                    return event_ptr;
                }
                (dx, dy)
            };
            if let Step::Carry { dx, dy } = repair {
                // The system does not move the cursor for this report. The injector does, and
                // the report itself goes no further, so that nothing applies it twice.
                if ctx.carry(dx, dy, None) {
                    return if ctx.should_suppress(true) { ptr::null_mut() } else { event_ptr };
                }
            }
            let corrected = raw != (dx, dy);
            if corrected { crate::warp::crossing::CORRECTED.set(Some(raw)); }
            let sink_suppress = (ctx.sink)(CapturedEvent::Move {
                x: loc.x,
                y: loc.y,
                dx,
                dy,
            });
            if corrected { crate::warp::crossing::CORRECTED.set(None); }
            let suppress = ctx.should_suppress(sink_suppress);
            if !suppress && (dx != 0.0 || dy != 0.0) {
                ffi::note_local_pointer_move();
            }
            if let Step::CatchUp { dx, dy } = repair {
                // After the report, and from the place the report itself names.
                ctx.carry(dx, dy, Some((loc.x, loc.y)));
            }
            suppress
        }
        CGEventType::LeftMouseDown | CGEventType::LeftMouseUp => {
            let down = event_type == CGEventType::LeftMouseDown;
            dispatch_button(ctx, Button::Left, down, grabbed)
        }
        CGEventType::RightMouseDown | CGEventType::RightMouseUp => {
            let down = event_type == CGEventType::RightMouseDown;
            dispatch_button(ctx, Button::Right, down, grabbed)
        }
        CGEventType::OtherMouseDown | CGEventType::OtherMouseUp => {
            let button_num =
                CGEvent::integer_value_field(Some(event), CGEventField::MouseEventButtonNumber);
            let button = match button_num {
                2 => Some(Button::Middle),
                3 => Some(Button::Back),
                4 => Some(Button::Forward),
                _ => None,
            };
            if let Some(button) = button {
                let down = event_type == CGEventType::OtherMouseDown;
                dispatch_button(ctx, button, down, grabbed)
            } else {
                false
            }
        }
        CGEventType::ScrollWheel => {
            let is_continuous = CGEvent::integer_value_field(
                Some(event),
                CGEventField::ScrollWheelEventIsContinuous,
            ) != 0;
            let scroll_phase = CGEvent::integer_value_field(
                Some(event),
                CGEventField::ScrollWheelEventScrollPhase,
            );
            let momentum_phase = CGEvent::integer_value_field(
                Some(event),
                CGEventField::ScrollWheelEventMomentumPhase,
            );
            let (point_axis1, point_axis2, line_axis1, line_axis2) = if is_continuous {
                (
                    CGEvent::double_value_field(
                        Some(event),
                        CGEventField::ScrollWheelEventPointDeltaAxis1,
                    ),
                    CGEvent::double_value_field(
                        Some(event),
                        CGEventField::ScrollWheelEventPointDeltaAxis2,
                    ),
                    0,
                    0,
                )
            } else {
                (
                    0.0,
                    0.0,
                    CGEvent::integer_value_field(
                        Some(event),
                        CGEventField::ScrollWheelEventDeltaAxis1,
                    ),
                    CGEvent::integer_value_field(
                        Some(event),
                        CGEventField::ScrollWheelEventDeltaAxis2,
                    ),
                )
            };
            let scroll = decode_mac_scroll(
                is_continuous,
                scroll_phase,
                momentum_phase,
                point_axis1,
                point_axis2,
                line_axis1,
                line_axis2,
            );
            let sink_suppress = (ctx.sink)(CapturedEvent::Scroll(scroll));
            ctx.should_suppress(sink_suppress)
        }
        CGEventType::KeyDown | CGEventType::KeyUp => {
            let keycode =
                CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode)
                    as u16;
            if let Some(usage) = keymap::mac_keycode_to_hid(keycode) {
                let down = event_type == CGEventType::KeyDown;
                // Auto-repeat keyDown reports `Key { usage, down: true }` (engine detects repeats
                // as `down: true` for an already-held key), unless the key was held locally before
                // grab (in which case we suppress the local repeat so it cannot stick on remote).
                let is_autorepeat = down
                    && CGEvent::integer_value_field(
                        Some(event),
                        CGEventField::KeyboardEventAutorepeat,
                    ) != 0;
                dispatch_key(ctx, usage, down, is_autorepeat, grabbed)
            } else {
                false
            }
        }
        CGEventType::FlagsChanged => {
            let keycode =
                CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode)
                    as u16;
            let flags = CGEvent::flags(Some(event));
            let (events, len) = ctx.flags_decoder.decode(keycode, flags.bits());
            match len {
                0 => false,
                1 => {
                    if let Some(CapturedEvent::Key { usage, down }) = events[0] {
                        dispatch_key(ctx, usage, down, false, grabbed)
                    } else {
                        false
                    }
                }
                _ => {
                    // CapsLock atomic toggle tap `[down, up]` leaves no key held locally.
                    let mut sink_suppress = false;
                    for ev in events.into_iter().take(len).flatten() {
                        if (ctx.sink)(ev) {
                            sink_suppress = true;
                        }
                    }
                    ctx.should_suppress(sink_suppress)
                }
            }
        }
        _ => false,
    };

    if suppress {
        ptr::null_mut()
    } else {
        event_ptr
    }
}

#[inline]
fn dispatch_button(ctx: &mut TapContext, button: Button, down: bool, grabbed: bool) -> bool {
    crate::warp::native::cancel();
    if down {
        // From this press on the cursor may be pinned by the program under it.
        ctx.sync_repair();
        ctx.button_ends_repair();
    }
    match ctx.local_held.decide_button(button, down, grabbed) {
        PassThroughDecision::PassThroughReleaseLocally => {
            let suppressed = (ctx.sink)(CapturedEvent::Button { button, down });
            ctx.should_suppress(suppressed)
        }
        PassThroughDecision::SuppressLocalAutoRepeat => true,
        PassThroughDecision::ForwardToSink => {
            let sink_suppress = (ctx.sink)(CapturedEvent::Button { button, down });
            let suppress = ctx.should_suppress(sink_suppress);
            ctx.local_held.record_button_outcome(button, down, suppress);
            suppress
        }
    }
}

#[inline]
fn dispatch_key(
    ctx: &mut TapContext,
    usage: u16,
    down: bool,
    is_autorepeat: bool,
    grabbed: bool,
) -> bool {
    match ctx.local_held.decide_key(usage, down, is_autorepeat, grabbed) {
        PassThroughDecision::PassThroughReleaseLocally => {
            let suppressed = (ctx.sink)(CapturedEvent::Key { usage, down });
            ctx.should_suppress(suppressed)
        }
        PassThroughDecision::SuppressLocalAutoRepeat => true,
        PassThroughDecision::ForwardToSink => {
            let sink_suppress = (ctx.sink)(CapturedEvent::Key { usage, down });
            let suppress = ctx.should_suppress(sink_suppress);
            ctx.local_held.record_key_outcome(usage, down, suppress);
            suppress
        }
    }
}
