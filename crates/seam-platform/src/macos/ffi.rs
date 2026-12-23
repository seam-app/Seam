//! Low-level macOS FFI helpers for APIs not exposed by the `objc2-*` crates:
//!
//! - `NSProcessInfo.beginActivityWithOptions:reason:` (`UserInitiatedAllowingIdleSystemSleep |
//!   LatencyCritical`): disables macOS App Nap and timer coalescing for the process lifetime.
//! - `pthread_set_qos_class_self_np` (`<pthread/qos.h>`): elevates the capture and inject threads
//!   to `QOS_CLASS_USER_INTERACTIVE` so Apple Silicon schedules them on Performance cores.
//! - Dynamic `dlsym` lookup of SkyLight/CoreGraphics `CGSSetConnectionProperty` and
//!   `CGSMainConnectionID` / `_CGSDefaultConnection`: enables `SetsCursorInBackground` so
//!   `CGDisplayHideCursor` works while Seam is not the frontmost application.
//! - Dynamic `dlsym` lookup of `CoreDisplay_DisplayCreateInfoDictionary`: retrieves human-readable
//!   display product names from any thread (without touching main-thread-only AppKit `NSScreen`).
//! - Dynamic `dlsym` lookup of the deprecated `CGSetLocalEventsSuppressionInterval`: the only
//!   known control for the quarter second in which macOS ignores the mouse after a cursor warp.
//! - Process-wide long-lived grab cursor hiding, parking, drift/watchdog re-assertion, and
//!   panic + `libc::atexit` restoration guards.

use std::cell::Cell;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Once, OnceLock};
use std::time::Instant;

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFGetTypeID, CFRetained, CFString, CFType, CGPoint, ConcreteType,
};
use objc2_core_graphics::{
    CGAssociateMouseAndMouseCursorPosition, CGDirectDisplayID, CGDisplayHideCursor,
    CGDisplayShowCursor, CGError, CGEvent, CGMainDisplayID,
    CGWarpMouseCursorPosition,
};
use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};

use super::logic::{cursor_drifted_from_park, next_watchdog_hide_count, ungrab_show_count};
use crate::warp::{GrabbedMove, ParkWarpFilter};

/// `QOS_CLASS_USER_INTERACTIVE` from `<sys/qos.h>` (`0x21`).
pub const QOS_CLASS_USER_INTERACTIVE: c_uint = 0x21;

/// Minimum interval (ms) between drift-triggered grab re-assertions inside the event tap.
const DRIFT_REASSERT_MIN_INTERVAL_MS: u64 = 100;
/// Grace window (ms) after entering grab or warping during which in-flight pre-warp edge events
/// do not trigger drift re-assertion.
const GRAB_SETTLE_MS: u64 = 150;

extern "C" {
    /// Sets the Quality-of-Service class and relative priority of the calling pthread.
    fn pthread_set_qos_class_self_np(qos_class: c_uint, relative_priority: c_int) -> c_int;
}

/// Elevate the calling thread to `QOS_CLASS_USER_INTERACTIVE` (relative priority 0).
pub fn set_current_thread_user_interactive_qos() {
    // SAFETY: `pthread_set_qos_class_self_np` is a standard macOS libpthread function
    // taking a `qos_class_t` (`0x21` = `QOS_CLASS_USER_INTERACTIVE`) and relative priority `0`.
    let rc = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
    if rc != 0 {
        tracing::warn!(
            rc,
            "pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE) failed"
        );
    }
}

/// Promote the calling thread to `QOS_CLASS_USER_INTERACTIVE` at most once per thread.
///
/// Used on the `MacInject` hot path so whichever thread drives input injection automatically runs
/// at User-Interactive QoS with near-zero per-call overhead (one thread-local boolean check).
#[inline]
pub fn ensure_current_thread_user_interactive_qos() {
    thread_local! {
        static QOS_PROMOTED: Cell<bool> = const { Cell::new(false) };
    }
    QOS_PROMOTED.with(|done| {
        if !done.get() {
            done.set(true);
            set_current_thread_user_interactive_qos();
        }
    });
}

// ---------------------------------------------------------------------------
// App Nap & timer-coalescing prevention (`init_process`)
// ---------------------------------------------------------------------------

/// Retained `NSProcessInfo` activity token held for the entire process lifetime.
struct ProcessActivityToken(
    #[allow(dead_code)] Retained<ProtocolObject<dyn NSObjectProtocol>>,
);

// SAFETY: Apple documents `NSProcessInfo.beginActivityWithOptions:reason:` as thread-safe, and
// the returned opaque activity token is only retained in a static `OnceLock` for the process
// lifetime (never mutated or dereferenced).
unsafe impl Send for ProcessActivityToken {}
unsafe impl Sync for ProcessActivityToken {}

static APP_NAP_ACTIVITY: OnceLock<ProcessActivityToken> = OnceLock::new();

/// Disable macOS App Nap and timer coalescing for the process lifetime via `NSProcessInfo`.
///
/// Safe to call multiple times; subsequent calls are no-ops.
pub fn init_process() {
    APP_NAP_ACTIVITY.get_or_init(|| {
        autoreleasepool(|_| {
            let process_info = NSProcessInfo::processInfo();
            let options = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
                | NSActivityOptions::LatencyCritical;
            let reason = NSString::from_str("Seam low-latency input forwarding");
            let token = process_info.beginActivityWithOptions_reason(options, &reason);
            tracing::info!(
                "Disabled macOS App Nap & timer coalescing (UserInitiatedAllowingIdleSystemSleep | LatencyCritical)"
            );
            ProcessActivityToken(token)
        })
    });
}

// ---------------------------------------------------------------------------
// Lock-free local pointer movement generation counter (Capture -> Inject sync)
// ---------------------------------------------------------------------------

/// Incremented by `MacCapture` whenever a non-Seam local pointer move passes through ungrabbed.
/// `MacInject` checks this counter to re-sync its internal cursor estimate whenever the local
/// user moves the Mac trackpad/mouse (critical in v0.2 `combine_devices` mode) without querying
/// WindowServer on every 1000 Hz remote injection packet.
static LOCAL_POINTER_GEN: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn note_local_pointer_move() {
    LOCAL_POINTER_GEN.fetch_add(1, Ordering::Release);
}

#[inline]
pub fn local_pointer_gen() -> u64 {
    LOCAL_POINTER_GEN.load(Ordering::Acquire)
}

// ---------------------------------------------------------------------------
// Dynamic SkyLight / CGS cursor-in-background helper
// ---------------------------------------------------------------------------

type CgsConnectionId = c_int;
type CgsDefaultConnectionFn = unsafe extern "C" fn() -> CgsConnectionId;
type CgsSetConnectionPropertyFn =
    unsafe extern "C" fn(CgsConnectionId, CgsConnectionId, *const CFString, *const CFType) -> CGError;

struct CgsSymbols {
    default_connection: CgsDefaultConnectionFn,
    set_connection_property: CgsSetConnectionPropertyFn,
}

static CGS_SYMBOLS: OnceLock<Option<CgsSymbols>> = OnceLock::new();

fn load_cgs_symbols() -> Option<&'static CgsSymbols> {
    CGS_SYMBOLS
        .get_or_init(|| {
            let lookup = |handle: *mut c_void, name: &CStr| -> *mut c_void {
                // SAFETY: `name` is a valid NUL-terminated C string; `handle` is either
                // `RTLD_DEFAULT` or a valid handle returned by `dlopen`.
                unsafe { libc::dlsym(handle, name.as_ptr()) }
            };

            let try_handle = |handle: *mut c_void| -> Option<CgsSymbols> {
                let conn_sym = {
                    let s = lookup(handle, c"CGSMainConnectionID");
                    if !s.is_null() {
                        s
                    } else {
                        lookup(handle, c"_CGSDefaultConnection")
                    }
                };
                let prop_sym = lookup(handle, c"CGSSetConnectionProperty");
                if conn_sym.is_null() || prop_sym.is_null() {
                    return None;
                }
                // SAFETY: Both symbols were resolved from SkyLight/CoreGraphics and match
                // Apple's CGS ABI: `CGSConnectionID fn(void)` and
                // `CGError fn(CGSConnectionID, CGSConnectionID, CFStringRef, CFTypeRef)`.
                let default_connection: CgsDefaultConnectionFn =
                    unsafe { std::mem::transmute(conn_sym) };
                let set_connection_property: CgsSetConnectionPropertyFn =
                    unsafe { std::mem::transmute(prop_sym) };
                Some(CgsSymbols {
                    default_connection,
                    set_connection_property,
                })
            };

            // First try already-loaded frameworks (CoreGraphics re-exports/links SkyLight).
            if let Some(syms) = try_handle(libc::RTLD_DEFAULT) {
                return Some(syms);
            }

            // Fallback: explicitly open SkyLight private framework (kept resident for process life).
            const SKYLIGHT_PATH: &CStr =
                c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
            // SAFETY: `SKYLIGHT_PATH` is a valid static NUL-terminated C string.
            let handle = unsafe { libc::dlopen(SKYLIGHT_PATH.as_ptr(), libc::RTLD_LAZY) };
            if handle.is_null() {
                tracing::debug!("SkyLight framework unavailable for SetsCursorInBackground");
                return None;
            }
            try_handle(handle)
        })
        .as_ref()
}

/// Enable (or re-assert) the private `SetsCursorInBackground` WindowServer connection property
/// so `CGDisplayHideCursor` / `CGDisplayShowCursor` work even when Seam is not the active app,
/// including after sleep/wake, screen lock, or WindowServer session resets.
pub fn enable_background_cursor_control() {
    static WARNED_MISSING: Once = Once::new();
    let Some(syms) = load_cgs_symbols() else {
        WARNED_MISSING.call_once(|| {
            tracing::warn!(
                "Could not resolve CGSSetConnectionProperty; cursor hiding may only work when Seam is frontmost"
            );
        });
        return;
    };

    let key = CFString::from_static_str("SetsCursorInBackground");
    let val = CFBoolean::new(true);
    let key_ptr: *const CFString = &*key;
    let val_ptr: *const CFType = val.as_ref();

    // SAFETY: `default_connection` returns the process's default WindowServer connection ID,
    // and `set_connection_property` borrows valid `CFString` and `CFBoolean` (`CFType`) refs.
    let err = unsafe {
        let cid = (syms.default_connection)();
        (syms.set_connection_property)(cid, cid, key_ptr, val_ptr)
    };
    if err != CGError::Success {
        tracing::warn!(
            ?err,
            "CGSSetConnectionProperty(SetsCursorInBackground) returned non-success"
        );
    }
}

// ---------------------------------------------------------------------------
// Process-wide local events suppression interval
// ---------------------------------------------------------------------------

/// `CGError CGSetLocalEventsSuppressionInterval(CFTimeInterval seconds)`.
type SetSuppressionIntervalFn = unsafe extern "C" fn(f64) -> c_int;

static SET_SUPPRESSION_INTERVAL_FN: OnceLock<Option<SetSuppressionIntervalFn>> = OnceLock::new();
/// Whether the last [`clear_local_events_suppression`] reached the system, for the focus trace.
static SUPPRESSION_CLEARED: AtomicBool = AtomicBool::new(false);

/// Ask macOS not to ignore this computer's own mouse and trackpad after a cursor warp made by
/// this process.
///
/// After `CGWarpMouseCursorPosition` the system keeps the mouse apart from the cursor for the
/// "local events suppression interval", 0.25 s by default: reports still arrive with their
/// deltas, but the cursor does not move and every report is located at the same point. While
/// the cursor is parked that changes nothing. It shows when the cursor comes home within that
/// time: it stands at the entry point while the hand keeps moving. Seam warps at every park, and
/// again whenever the parked cursor is found away from its place.
///
/// Associating mouse and cursor again ends it on some versions of macOS and not on others;
/// there the interval has to be zero when the warp is made (Wine's `setCursorPosition:` does
/// both; Input Leap sets it when the cursor leaves and when it returns, "to avoid a hesitating
/// cursor when transitioning to the primary screen"). The interval that counts for a warp is the
/// process-wide one set by this deprecated call. The interval of a `CGEventSource` (tried in
/// 0.8.3, on a temporary source) belongs to events posted with that source.
///
/// Resolved at run time, so a system without the symbol loses nothing but this call.
/// Type-checked only: what it changes on a Mac has not been measured.
pub fn clear_local_events_suppression() {
    static WARNED_MISSING: Once = Once::new();
    let set_interval = *SET_SUPPRESSION_INTERVAL_FN.get_or_init(|| {
        // SAFETY: the name is a static NUL-terminated C string.
        let sym = unsafe {
            libc::dlsym(libc::RTLD_DEFAULT, c"CGSetLocalEventsSuppressionInterval".as_ptr())
        };
        // SAFETY: the symbol exported by CoreGraphics has the C signature
        // `CGError CGSetLocalEventsSuppressionInterval(CFTimeInterval)`.
        (!sym.is_null())
            .then(|| unsafe { std::mem::transmute::<*mut c_void, SetSuppressionIntervalFn>(sym) })
    });
    let Some(set_interval) = set_interval else {
        WARNED_MISSING.call_once(|| {
            tracing::warn!(
                "Could not resolve CGSetLocalEventsSuppressionInterval; the cursor may stand still for a moment when it returns to this Mac"
            );
        });
        return;
    };
    // SAFETY: a plain C call that takes a number of seconds.
    let err = unsafe { set_interval(0.0) };
    SUPPRESSION_CLEARED.store(err == 0, Ordering::Release);
}

/// Whether macOS accepted the last request to end the suppression interval.
#[inline]
pub fn local_events_suppression_cleared() -> bool {
    SUPPRESSION_CLEARED.load(Ordering::Acquire)
}

// ---------------------------------------------------------------------------
// Dynamic CoreDisplay product name lookup (thread-safe off-main-thread fallback)
// ---------------------------------------------------------------------------

type CoreDisplayCreateInfoDictFn =
    unsafe extern "C" fn(CGDirectDisplayID) -> *const CFDictionary;

static CORE_DISPLAY_INFO_FN: OnceLock<Option<CoreDisplayCreateInfoDictFn>> = OnceLock::new();

fn load_core_display_info_fn() -> Option<CoreDisplayCreateInfoDictFn> {
    *CORE_DISPLAY_INFO_FN.get_or_init(|| {
        const COREDISPLAY_PATH: &CStr =
            c"/System/Library/Frameworks/CoreDisplay.framework/CoreDisplay";
        const SYM_NAME: &CStr = c"CoreDisplay_DisplayCreateInfoDictionary";

        // SAFETY: Both C strings are static and NUL-terminated.
        let sym = unsafe {
            let mut s = libc::dlsym(libc::RTLD_DEFAULT, SYM_NAME.as_ptr());
            if s.is_null() {
                let handle = libc::dlopen(COREDISPLAY_PATH.as_ptr(), libc::RTLD_LAZY);
                if !handle.is_null() {
                    s = libc::dlsym(handle, SYM_NAME.as_ptr());
                }
            }
            s
        };

        if sym.is_null() {
            return None;
        }
        // SAFETY: Resolved `CoreDisplay_DisplayCreateInfoDictionary` has C signature
        // `CFDictionaryRef CoreDisplay_DisplayCreateInfoDictionary(CGDirectDisplayID)`.
        Some(unsafe { std::mem::transmute::<*mut c_void, CoreDisplayCreateInfoDictFn>(sym) })
    })
}

/// Query a display's localized product name via `CoreDisplay_DisplayCreateInfoDictionary`.
///
/// Safe to call from any thread. Returns `None` if the private symbol is unavailable or the
/// display does not report a `"DisplayProductName"` dictionary.
pub fn core_display_product_name(display_id: CGDirectDisplayID) -> Option<String> {
    let func = load_core_display_info_fn()?;
    // SAFETY: `func` follows the CoreFoundation Create rule, returning either NULL or a
    // +1 retained `CFDictionaryRef` owned by the caller.
    let dict_ptr = unsafe { func(display_id) };
    let dict_nn = NonNull::new(dict_ptr.cast_mut())?;
    // SAFETY: `dict_nn` is non-null and has +1 retain count from `CoreDisplay_DisplayCreateInfoDictionary`.
    let info_dict = unsafe { CFRetained::from_raw(dict_nn) };

    // Verify top-level object really is a CFDictionary before calling dictionary APIs.
    if CFGetTypeID(Some(&info_dict)) != CFDictionary::type_id() {
        return None;
    }

    let product_name_key = CFString::from_static_str("DisplayProductName");
    let key_void: *const c_void = (&*product_name_key as *const CFString).cast();
    // SAFETY: `info_dict` is a valid CFDictionary with CFString keys.
    let names_raw = unsafe { info_dict.value(key_void) };
    if names_raw.is_null() {
        return None;
    }

    // SAFETY: `names_raw` is a non-null CFType value borrowed from `info_dict` (which outlives
    // this function). We verify its CFTypeID before casting to `CFDictionary`.
    let names_cftype: &CFType = unsafe { &*names_raw.cast::<CFType>() };
    if CFGetTypeID(Some(names_cftype)) != CFDictionary::type_id() {
        return None;
    }
    // SAFETY: Confirmed `CFGetTypeID == CFDictionary::type_id()`.
    let names_dict: &CFDictionary = unsafe { &*names_raw.cast::<CFDictionary>() };

    let count = names_dict.count();
    if count <= 0 {
        return None;
    }
    let count_usize = count as usize;
    let mut keys: Vec<*const c_void> = vec![std::ptr::null(); count_usize];
    let mut vals: Vec<*const c_void> = vec![std::ptr::null(); count_usize];
    // SAFETY: Both `keys` and `vals` buffers have length `count` matching `names_dict.count()`.
    unsafe {
        names_dict.keys_and_values(keys.as_mut_ptr(), vals.as_mut_ptr());
    }

    let mut fallback: Option<String> = None;
    let mut en_match: Option<String> = None;
    let str_type_id = CFString::type_id();

    for (&k_ptr, &v_ptr) in keys.iter().zip(vals.iter()) {
        if k_ptr.is_null() || v_ptr.is_null() {
            continue;
        }
        // SAFETY: Both pointers are non-null borrowed CFType entries from `names_dict`; we check
        // `CFGetTypeID` before interpreting them as `CFString`.
        let k_cf: &CFType = unsafe { &*k_ptr.cast::<CFType>() };
        let v_cf: &CFType = unsafe { &*v_ptr.cast::<CFType>() };
        if CFGetTypeID(Some(k_cf)) != str_type_id || CFGetTypeID(Some(v_cf)) != str_type_id {
            continue;
        }
        // SAFETY: Both verified to have `CFString::type_id()`.
        let locale = unsafe { &*k_ptr.cast::<CFString>() }.to_string();
        let name = unsafe { &*v_ptr.cast::<CFString>() }.to_string();
        if name.is_empty() {
            continue;
        }
        if locale == "en_US" {
            return Some(name);
        }
        if en_match.is_none()
            && (locale == "en" || locale.starts_with("en_") || locale.starts_with("en-"))
        {
            en_match = Some(name);
        } else if fallback.is_none() {
            fallback = Some(name);
        }
    }

    en_match.or(fallback)
}

// ---------------------------------------------------------------------------
// Global grab / cursor-visibility state, long-lived re-assertion & panic guards
// ---------------------------------------------------------------------------

// Normal release returns to the entry-warp caller only after any running
// watchdog, display recovery or drift park has finished. Panic/exit cleanup
// remains lock-free, including if a panic originated inside a cursor effect.
static CURSOR_EFFECT: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Tracks whether this process currently holds a cursor grab (dissociated + hidden + parked).
static GLOBAL_GRAB_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Number of outstanding `CGDisplayHideCursor` calls made while grabbed so `force_ungrab_os`
/// drains the exact refcount cleanly (lock-free so panic/atexit handlers can never deadlock).
static GLOBAL_HIDE_COUNT: AtomicU32 = AtomicU32::new(0);
/// Whether `PARK_X_BITS`/`PARK_Y_BITS` hold a valid parked center coordinate.
static PARK_VALID: AtomicBool = AtomicBool::new(false);
static PARK_X_BITS: AtomicU64 = AtomicU64::new(0);
static PARK_Y_BITS: AtomicU64 = AtomicU64::new(0);
/// The displacement of park warps that no pointer event has accounted for yet. See
/// [`crate::warp`]. Written under `CURSOR_EFFECT` by whoever warps, read by the event tap.
static PARK_WARP: std::sync::Mutex<ParkWarpFilter> = std::sync::Mutex::new(ParkWarpFilter::new());
/// Time of the last park warp, for suppressing premature drift detection while WindowServer
/// settles.
static LAST_WARP_MS: AtomicU64 = AtomicU64::new(0);
/// When the last grab ended, for [`ms_since_ungrab`]. Zero before the first one.
static LAST_UNGRAB_MS: AtomicU64 = AtomicU64::new(0);
/// How long before the last grab ended the cursor was last warped, for
/// [`ms_from_warp_to_ungrab`]. `u64::MAX` when unknown.
static WARP_TO_UNGRAB_MS: AtomicU64 = AtomicU64::new(u64::MAX);
/// Monotonic process baseline + last drift re-assertion timestamp (ms) for tap-callback throttling.
static MONO_EPOCH: OnceLock<Instant> = OnceLock::new();
static LAST_DRIFT_REASSERT_MS: AtomicU64 = AtomicU64::new(0);
/// How long after a park warp pointer moves are watched for a pause (see
/// [`longest_pause_after_park_ms`]). Longer than the 250 ms macOS may suppress them for.
const PARK_PAUSE_WATCH_MS: u64 = 400;
/// Open from a park warp until the first pointer move after [`PARK_PAUSE_WATCH_MS`].
static PARK_PAUSE_WATCH_OPEN: AtomicBool = AtomicBool::new(false);
static PARK_PAUSE_LAST_MOVE_MS: AtomicU64 = AtomicU64::new(0);
static PARK_PAUSE_MAX_GAP_MS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn monotonic_ms() -> u64 {
    let base = MONO_EPOCH.get_or_init(Instant::now);
    base.elapsed().as_millis().max(1).min(u128::from(u64::MAX)) as u64
}

/// Install one-time process exit (`atexit`) and panic hooks to restore the cursor if grabbed.
pub fn install_grab_restore_guards() {
    static GUARD_INIT: Once = Once::new();
    GUARD_INIT.call_once(|| {
        // 1. Register C `atexit` handler for normal process termination.
        extern "C" fn restore_on_exit() {
            force_ungrab_os();
        }
        // SAFETY: `restore_on_exit` is a plain `extern "C"` function that only touches atomics
        // and calls CoreGraphics ungrab APIs.
        unsafe {
            libc::atexit(restore_on_exit);
        }

        // 2. Chain onto the existing panic hook so panics on any thread restore the cursor.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            force_ungrab_os();
            prev_hook(info);
        }));
    });
}

/// Dissociate mouse motion from cursor position and park the cursor at `park_pt` without
/// transiently re-associating (`true`) while grabbed.
fn park_and_dissociate(park_pt: Option<(f64, f64)>) {
    let assoc_err = CGAssociateMouseAndMouseCursorPosition(false);
    if assoc_err != CGError::Success {
        tracing::warn!(
            ?assoc_err,
            "CGAssociateMouseAndMouseCursorPosition(false) failed"
        );
    }
    if let Some((px, py)) = park_pt {
        let before = cursor_location();
        let warp_ms = monotonic_ms();
        // The next pointer event will carry this displacement on top of the hand's motion.
        PARK_WARP
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note_warp(before, (px, py), warp_ms);
        LAST_WARP_MS.store(warp_ms, Ordering::Release);
        PARK_PAUSE_LAST_MOVE_MS.store(warp_ms, Ordering::Relaxed);
        PARK_PAUSE_MAX_GAP_MS.store(0, Ordering::Relaxed);
        PARK_PAUSE_WATCH_OPEN.store(true, Ordering::Release);
        // The warp must not leave the mouse apart from the cursor for a quarter second: the
        // cursor may come home sooner than that.
        clear_local_events_suppression();
        let warp_err = CGWarpMouseCursorPosition(CGPoint::new(px, py));
        if warp_err != CGError::Success {
            tracing::debug!(?warp_err, px, py, "CGWarpMouseCursorPosition failed");
        }
        // Re-affirm dissociation, never passing `true` while grabbed. Whether this also ends
        // the warp's suppression interval was never measured; see
        // `clear_local_events_suppression`.
        let _ = CGAssociateMouseAndMouseCursorPosition(false);

        // Adopt the actual post-warp coordinate if WindowServer rounded/clamped it slightly so the
        // 500 ms watchdog never loops on sub-point/clamped discrepancies.
        let (actual_x, actual_y) = CGEvent::new(None)
            .map(|ev| {
                let p = CGEvent::location(Some(&ev));
                if (p.x - px).abs() <= 16.0 && (p.y - py).abs() <= 16.0 {
                    (p.x, p.y)
                } else {
                    (px, py)
                }
            })
            .unwrap_or((px, py));
        PARK_WARP
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .adopt_park((actual_x, actual_y));
        PARK_X_BITS.store(actual_x.to_bits(), Ordering::Relaxed);
        PARK_Y_BITS.store(actual_y.to_bits(), Ordering::Relaxed);
        PARK_VALID.store(true, Ordering::Release);
    }
}

/// Where the cursor is now, in global Quartz points.
pub fn cursor_location() -> Option<(f64, f64)> {
    CGEvent::new(None).map(|ev| {
        let p = CGEvent::location(Some(&ev));
        (p.x, p.y)
    })
}

/// Call for every real pointer move seen while grabbed. Returns, once per park warp, the longest
/// time without such a move in the first [`PARK_PAUSE_WATCH_MS`] after the warp, for the focus
/// trace. While the hand keeps moving, a value near 250 means macOS suppressed the trackpad after
/// the warp; a value near the device's event interval means it did not. Moves computed before the
/// warp can still arrive right after it, so the time to the first move alone would not show this.
#[inline]
pub fn longest_pause_after_park_ms() -> Option<u64> {
    if !PARK_PAUSE_WATCH_OPEN.load(Ordering::Acquire) {
        return None;
    }
    let now = monotonic_ms();
    let gap = now.saturating_sub(PARK_PAUSE_LAST_MOVE_MS.swap(now, Ordering::Relaxed));
    let longest = PARK_PAUSE_MAX_GAP_MS.fetch_max(gap, Ordering::Relaxed).max(gap);
    let last_warp = LAST_WARP_MS.load(Ordering::Acquire);
    if last_warp != 0 && now.saturating_sub(last_warp) < PARK_PAUSE_WATCH_MS {
        return None;
    }
    PARK_PAUSE_WATCH_OPEN
        .swap(false, Ordering::AcqRel)
        .then_some(longest)
}

/// What the hand did in a pointer move seen while grabbed, or `None` when the event holds
/// nothing of the hand (a zero delta, or only the displacement of our own park warp).
///
/// The event that follows `CGWarpMouseCursorPosition` carries the warp displacement on top of
/// the hand's motion (see [`crate::warp`]). `last_hand` is the hand's previous delta and when it
/// was seen on [`capture_clock_ms`].
#[inline]
pub fn filter_grabbed_move(
    loc_x: f64,
    loc_y: f64,
    dx: f64,
    dy: f64,
    last_hand: Option<(f64, f64, u64)>,
) -> Option<(f64, f64)> {
    let now_ms = monotonic_ms();
    let mut filter = PARK_WARP.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((hx, hy, at_ms)) = last_hand {
        filter.note_hand(hx, hy, at_ms);
    }
    let owed = filter.pending_jump();
    let park = filter.pending_park();
    let (hint_x, hint_y) = filter.hand_hint(now_ms);
    let verdict = filter.on_grabbed_move((loc_x, loc_y), dx, dy, now_ms);
    drop(filter);
    let ms_after_park = now_ms.saturating_sub(LAST_WARP_MS.load(Ordering::Acquire));
    // Every move of the moments after a park, also when nothing is owed any more: a
    // displacement that comes late, in two reports or away from the park point shows here.
    if crate::trace_focus_enabled() && (owed.is_some() || ms_after_park <= crate::warp::WARP_SETTLE_MS) {
        let (hand_dx, hand_dy) = verdict.delta().unwrap_or((0.0, 0.0));
        // Everything the filter decided from, so that one line shows why.
        tracing::info!(
            target: "seam_focus",
            dx,
            dy,
            jump_x = owed.map(|j| j.0),
            jump_y = owed.map(|j| j.1),
            hand_dx,
            hand_dy,
            loc_x,
            loc_y,
            park_x = park.map(|p| p.0),
            park_y = park.map(|p| p.1),
            hint_x,
            hint_y,
            corrected = !matches!(verdict, GrabbedMove::Hand { .. }),
            ms_after_park,
            "macos capture move after park"
        );
    }
    verdict.delta()
}

/// Milliseconds since the last grab ended, while that is less than `within_ms`. For the focus
/// trace: the pointer events of the moments after the cursor came home.
#[inline]
pub fn ms_since_ungrab(within_ms: u64) -> Option<u64> {
    let at = LAST_UNGRAB_MS.load(Ordering::Acquire);
    let since = monotonic_ms().saturating_sub(at);
    (at != 0 && since < within_ms).then_some(since)
}

/// How long before the last grab ended the hidden cursor was last warped (milliseconds), for the
/// focus trace. Under 250 the release fell inside the suppression interval of that warp.
#[inline]
pub fn ms_from_warp_to_ungrab() -> Option<u64> {
    let ms = WARP_TO_UNGRAB_MS.load(Ordering::Acquire);
    (ms != u64::MAX).then_some(ms)
}

/// The clock [`filter_grabbed_move`] reads, for stamping the hand's last movement.
#[inline]
pub fn capture_clock_ms() -> u64 {
    monotonic_ms()
}

/// Drain any outstanding `CGDisplayHideCursor` refcounts and re-associate mouse/cursor.
fn drain_ungrab_os() {
    let count = ungrab_show_count(GLOBAL_HIDE_COUNT.swap(0, Ordering::SeqCst));
    let _ = CGAssociateMouseAndMouseCursorPosition(true);
    let main_id = CGMainDisplayID();
    for _ in 0..count {
        let _ = CGDisplayShowCursor(main_id);
    }
}

/// Apply OS cursor grab (`grab = true`) or ungrab (`grab = false`).
///
/// When entering grab, parks the cursor at `park_pt` (center of largest display), dissociates
/// mouse from cursor, enables `SetsCursorInBackground`, and hides the cursor.
/// Returns `true` if the OS grab state actually transitioned.
pub fn set_grab_os(grab: bool, park_pt: Option<(f64, f64)>) -> bool {
    let _guard = CURSOR_EFFECT.lock().unwrap_or_else(|e| e.into_inner());
    if grab {
        install_grab_restore_guards();
        if GLOBAL_GRAB_ACTIVE
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            enable_background_cursor_control();
            PARK_WARP.lock().unwrap_or_else(|e| e.into_inner()).begin_grab();
            park_and_dissociate(park_pt);
            let hide_err = CGDisplayHideCursor(CGMainDisplayID());
            if hide_err != CGError::Success {
                tracing::warn!(?hide_err, "CGDisplayHideCursor failed");
            }
            GLOBAL_HIDE_COUNT.fetch_add(1, Ordering::SeqCst);

            // Handle race if `force_ungrab_os()` ran concurrently before we finished hiding.
            if !GLOBAL_GRAB_ACTIVE.load(Ordering::SeqCst) {
                drain_ungrab_os();
            }
            return true;
        }
        false
    } else {
        // Before mouse and cursor are associated again. See the function's comment.
        clear_local_events_suppression();
        force_ungrab_os()
    }
}

/// Re-assert grab after a system event (display reconfiguration, sleep/wake, screen lock/unlock,
/// fast user switching, tap re-enabled, or cursor drift).
///
/// Re-applies `SetsCursorInBackground`, re-parks at `park_pt`, re-dissociates, and rebalances
/// the process hide counter to 1 so WindowServer reliably hides the cursor without refcount leak.
pub fn reassert_grab_on_system_event(park_pt: Option<(f64, f64)>) {
    let _guard = CURSOR_EFFECT.lock().unwrap_or_else(|e| e.into_inner());
    if !is_grab_active() {
        return;
    }
    enable_background_cursor_control();
    park_and_dissociate(park_pt);

    let prev = GLOBAL_HIDE_COUNT.swap(0, Ordering::SeqCst);
    let main_id = CGMainDisplayID();
    for _ in 0..prev {
        let _ = CGDisplayShowCursor(main_id);
    }

    if is_grab_active() {
        let _ = CGDisplayHideCursor(main_id);
        GLOBAL_HIDE_COUNT.fetch_add(1, Ordering::SeqCst);
        if !is_grab_active() {
            drain_ungrab_os();
        }
    } else {
        let _ = CGAssociateMouseAndMouseCursorPosition(true);
    }
}

/// Periodic watchdog tick while grabbed (invoked every ~500 ms ONLY while grabbed):
/// - Re-asserts mouse/cursor dissociation (idempotent, zero flicker).
/// - Re-parks if the OS cursor genuinely drifted away from the parked center (outside the settle
///   grace window, e.g. Mission Control).
/// - If another app made the cursor visible (`CGCursorIsVisible`), re-enables
///   `SetsCursorInBackground` and calls `CGDisplayHideCursor` (bounded by `MAX_WATCHDOG_HIDE_STACK`).
pub fn watchdog_reassert_grab(park_pt: Option<(f64, f64)>) {
    let _guard = CURSOR_EFFECT.lock().unwrap_or_else(|e| e.into_inner());
    if !is_grab_active() {
        return;
    }

    let _ = CGAssociateMouseAndMouseCursorPosition(false);

    let last_warp = LAST_WARP_MS.load(Ordering::Acquire);
    let settled = last_warp == 0 || monotonic_ms().saturating_sub(last_warp) >= GRAB_SETTLE_MS;

    // Check whether the cursor genuinely drifted away from its parked position.
    if settled && PARK_VALID.load(Ordering::Acquire) {
        if let Some(ev) = CGEvent::new(None) {
            let pt = CGEvent::location(Some(&ev));
            let px = f64::from_bits(PARK_X_BITS.load(Ordering::Relaxed));
            let py = f64::from_bits(PARK_Y_BITS.load(Ordering::Relaxed));
            if cursor_drifted_from_park(pt.x, pt.y, px, py) {
                park_and_dissociate(park_pt);
            }
        }
    } else if !PARK_VALID.load(Ordering::Acquire) && park_pt.is_some() {
        park_and_dissociate(park_pt);
    }

    // `CGCursorIsVisible` is marked deprecated in Apple's headers alongside legacy screen-capture
    // APIs, yet still reports WindowServer cursor visibility on macOS 15/26. We bound stacked
    // re-hides by `MAX_WATCHDOG_HIDE_STACK` so even if a future OS stubs it to `true`, refcounts
    // remain tiny and cleanly balanced on ungrab.
    #[allow(deprecated)]
    let visible = objc2_core_graphics::CGCursorIsVisible();
    if visible && is_grab_active() {
        enable_background_cursor_control();
        let mut cur = GLOBAL_HIDE_COUNT.load(Ordering::Acquire);
        while let Some(next) = next_watchdog_hide_count(cur) {
            match GLOBAL_HIDE_COUNT.compare_exchange_weak(
                cur,
                next,
                Ordering::SeqCst,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let _ = CGDisplayHideCursor(CGMainDisplayID());
                    if !is_grab_active() {
                        drain_ungrab_os();
                    }
                    break;
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

/// Hot-path drift check called on `MouseMoved`/`*Dragged` inside `CGEventTap` while grabbed.
///
/// Skips during `GRAB_SETTLE_MS` after grab/warp so in-flight pre-warp edge events never trigger a
/// spurious re-assertion. When genuine drift is detected, re-parks and re-dissociates without
/// calling `CGDisplayShowCursor` (avoids visible cursor flashes/jumps).
#[inline]
pub fn check_and_reassert_grab_drift(
    loc_x: f64,
    loc_y: f64,
    park_pt_fn: impl FnOnce() -> Option<(f64, f64)>,
) {
    if !PARK_VALID.load(Ordering::Acquire) {
        return;
    }
    let now_ms = monotonic_ms();
    let last_warp = LAST_WARP_MS.load(Ordering::Acquire);
    if last_warp != 0 && now_ms.saturating_sub(last_warp) < GRAB_SETTLE_MS {
        return;
    }
    let px = f64::from_bits(PARK_X_BITS.load(Ordering::Relaxed));
    let py = f64::from_bits(PARK_Y_BITS.load(Ordering::Relaxed));
    if !cursor_drifted_from_park(loc_x, loc_y, px, py) {
        return;
    }

    let prev_ms = LAST_DRIFT_REASSERT_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(prev_ms) < DRIFT_REASSERT_MIN_INTERVAL_MS {
        return;
    }
    if LAST_DRIFT_REASSERT_MS
        .compare_exchange(prev_ms, now_ms, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        tracing::debug!(
            loc_x,
            loc_y,
            px,
            py,
            "Cursor drifted from park point while grabbed; re-parking without cursor flash"
        );
        let _guard = CURSOR_EFFECT.lock().unwrap_or_else(|e| e.into_inner());
        if is_grab_active() {
            enable_background_cursor_control();
            park_and_dissociate(park_pt_fn());
        }
    }
}

/// Returns `true` if a process-wide cursor grab is currently active.
#[inline]
pub fn is_grab_active() -> bool {
    GLOBAL_GRAB_ACTIVE.load(Ordering::Acquire)
}

/// The standstill repair's first step (see `crate::standstill`): associate mouse and cursor
/// once more, some reports after a release that left the cursor standing. Idempotent. Never
/// while a grab is active, and never waiting: `false` when a grab or a release is under way.
pub fn reassociate_after_release() -> bool {
    let Ok(_guard) = CURSOR_EFFECT.try_lock() else {
        return false;
    };
    if is_grab_active() {
        return false;
    }
    clear_local_events_suppression();
    let _ = CGAssociateMouseAndMouseCursorPosition(true);
    true
}

/// Whether the system shows a cursor. Hidden right after a release of ours, another program
/// hides it: a game or a drawing program that holds the cursor itself.
pub fn cursor_is_visible() -> bool {
    #[allow(deprecated)]
    let visible = objc2_core_graphics::CGCursorIsVisible();
    visible
}

/// Unconditionally release any active OS cursor grab (idempotent, lock-free, safe from
/// panic/exit/tap thread).
///
/// Returns `true` if a grab was active and released.
pub fn force_ungrab_os() -> bool {
    if GLOBAL_GRAB_ACTIVE
        .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        PARK_VALID.store(false, Ordering::Release);
        let now_ms = monotonic_ms();
        let last_warp = LAST_WARP_MS.swap(0, Ordering::AcqRel);
        let since_warp = if last_warp == 0 { u64::MAX } else { now_ms.saturating_sub(last_warp) };
        WARP_TO_UNGRAB_MS.store(since_warp, Ordering::Release);
        LAST_UNGRAB_MS.store(now_ms, Ordering::Release);
        drain_ungrab_os();
        return true;
    }
    false
}

/// Unconditionally re-associate the mouse with the cursor position and ensure the cursor is shown
/// at startup (harmless when no grab is active; heals a stale cursor state after an abrupt exit).
pub fn heal_cursor() {
    GLOBAL_GRAB_ACTIVE.store(false, Ordering::SeqCst);
    PARK_VALID.store(false, Ordering::Release);
    PARK_WARP.lock().unwrap_or_else(|e| e.into_inner()).begin_grab();
    LAST_WARP_MS.store(0, Ordering::Release);
    drain_ungrab_os();
}

/// Suppress unused import lint if `c_char` is only referenced on macOS signatures.
#[allow(dead_code)]
const _C_CHAR_CHECK: usize = std::mem::size_of::<c_char>();
