//! Windows platform backend (`windows` crate).
//!
//! Provides:
//! - Process-level latency & DPI initialization ([`init_process`], [`set_high_timer_resolution`]):
//!   Per-Monitor DPI Awareness v2, EcoQoS/power-throttling opt-out, `ABOVE_NORMAL` priority class,
//!   and balanced `timeBeginPeriod(1)`/`timeEndPeriod(1)` control while peers are connected.
//! - Display enumeration, friendly names, stable IDs, physical↔logical coordinate transforms,
//!   checked multi-monitor union stepping, and `WM_DISPLAYCHANGE` watching ([`displays`]).
//! - Low-level mouse/keyboard capture (`WH_MOUSE_LL` + `WH_KEYBOARD_LL`), Raw Input mouse vs.
//!   Precision Touchpad scroll classification with synthesized gesture phases, process-bound
//!   cursor shield grab mode resilient to display/sleep/lock/UAC transitions, passthrough release
//!   tracking, emergency hotkey (`Ctrl+Alt+Shift+Esc`), and `LowLevelHooksTimeout` watchdog
//!   ([`capture`], [`cursor`]).
//! - `SendInput`-based mouse/keyboard/scroll injection with multi-monitor union clamping,
//!   `move_rel_checked`, and `SEAM_MAGIC` tagging ([`inject`]).
//! - A click-through overlay that draws the pointer on a computer without a pointing device while
//!   another computer drives it ([`overlay`]).
//! - The focus cue: a click-through window that exists only while a cue is shown ([`cue`]).
//! - Process elevation inspection and optional UAC relaunch ([`permissions`]).

mod capture;
mod cue;
mod cursor;
mod displays;
mod inject;
mod overlay;
mod permissions;
mod raw_input;

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};

use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod, TIMERR_NOERROR};
use windows::Win32::System::Threading::{
    GetCurrentProcess, ProcessPowerThrottling, SetPriorityClass, SetProcessInformation,
    ABOVE_NORMAL_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwareness, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, PROCESS_PER_MONITOR_DPI_AWARE,
};

use crate::{Capture, Displays, Inject, PermissionKind, PermissionStatus};

static PROCESS_INIT: Once = Once::new();
static HIGH_TIMER_RES_ACTIVE: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
/// Incremented by `WindowsCapture` whenever a real non-Seam local pointer move passes through
/// ungrabbed, so `WindowsInject` resyncs from `GetCursorPos()` on local movement without letting
/// lagging `GetCursorPos()` (e.g. old park center right after `move_abs`) rewind/teleport remote
/// motion.
static LOCAL_POINTER_GEN: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(crate) fn note_local_pointer_move() {
    LOCAL_POINTER_GEN.fetch_add(1, Ordering::Release);
}

#[inline]
pub(crate) fn local_pointer_gen() -> u64 {
    LOCAL_POINTER_GEN.load(Ordering::Acquire)
}

/// Disable Windows EcoQoS (execution-speed power throttling) and Windows 11 background timer
/// resolution throttling so Seam maintains sub-millisecond input latency even when its window is
/// hidden in the system tray.
fn disable_power_throttling() {
    let full = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle; `full` is a valid
    // `PROCESS_POWER_THROTTLING_STATE` matching `ProcessPowerThrottling` and its exact byte size.
    let res = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&full as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if let Err(err) = res {
        tracing::debug!(
            error = %err,
            "SetProcessInformation(ProcessPowerThrottling with IGNORE_TIMER_RESOLUTION) failed; retrying EXECUTION_SPEED only"
        );
        let exec_only = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // SAFETY: Same as above, targeting Windows 10 builds that predate IGNORE_TIMER_RESOLUTION.
        if let Err(fallback_err) = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&exec_only as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        } {
            tracing::debug!(
                error = %fallback_err,
                "SetProcessInformation(ProcessPowerThrottling EXECUTION_SPEED) failed"
            );
        }
    }
}

/// Initialize process-wide Windows settings:
/// 1. Per-Monitor DPI Awareness v2.
/// 2. Disable EcoQoS / power throttling and Windows 11 background timer-resolution throttling.
/// 3. Elevate process priority class to `ABOVE_NORMAL_PRIORITY_CLASS`.
///
/// Should be called once at daemon/app startup before creating any windows. Idempotent.
pub fn init_process() {
    PROCESS_INIT.call_once(|| {
        // SAFETY: `SetProcessDpiAwarenessContext` is a process-wide Win32 configuration call
        // with no pointer arguments or lifetime preconditions.
        let res = unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
        };
        if let Err(err) = res {
            tracing::debug!(
                error = %err,
                "SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2) failed; falling back to SetProcessDpiAwareness"
            );
            // SAFETY: `SetProcessDpiAwareness` takes a plain enum value and returns HRESULT.
            // `E_ACCESSDENIED` simply means awareness was already configured (e.g. via manifest).
            if let Err(fallback_err) =
                unsafe { SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE) }
            {
                tracing::debug!(
                    error = %fallback_err,
                    "SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE) returned error (may already be set)"
                );
            }
        }

        disable_power_throttling();

        // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle; `ABOVE_NORMAL_PRIORITY_CLASS`
        // reduces scheduling stalls without starving OS/kernel threads like REALTIME would.
        if let Err(err) = unsafe { SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS) }
        {
            tracing::debug!(
                error = %err,
                "SetPriorityClass(ABOVE_NORMAL_PRIORITY_CLASS) failed"
            );
        }
    });
}

/// Enable or disable 1 ms Windows multimedia timer resolution (`timeBeginPeriod(1)` /
/// `timeEndPeriod(1)`).
///
/// Strictly balanced and idempotent: calling with `true` multiple times issues only one
/// `timeBeginPeriod(1)`, and calling with `false` issues a matching `timeEndPeriod(1)` only when
/// currently active.
pub fn set_high_timer_resolution(on: bool) {
    let mut active = HIGH_TIMER_RES_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if *active == on {
        return;
    }
    // Keep the state transition and the corresponding WinMM call in the same order.
    let result = unsafe { if on { timeBeginPeriod(1) } else { timeEndPeriod(1) } };
    if result == TIMERR_NOERROR {
        *active = on;
    } else {
        tracing::debug!(code = result, on, "Windows timer resolution change failed");
    }
}

/// Unconditionally restore Windows system cursors and clear any cursor clip left behind by a
/// previous crash or abrupt termination.
pub fn heal_cursor() {
    cursor::heal_cursor();
}

/// Construct the Windows backend implementations of [`Displays`], [`Capture`], and [`Inject`].
pub fn backend() -> (Box<dyn Displays>, Box<dyn Capture>, Box<dyn Inject>) {
    init_process();
    let cache = Arc::new(displays::DisplayCache::new());
    let disp = displays::WindowsDisplays::new(Arc::clone(&cache));
    let cap = capture::WindowsCapture::new(Arc::clone(&cache));
    let inj = inject::WindowsInject::new(cache);
    (Box::new(disp), Box::new(cap), Box::new(inj))
}

/// Query Windows elevation status and permission guidance.
pub fn permissions() -> PermissionStatus {
    permissions::permissions()
}

/// Offer to relaunch the current process elevated via UAC (`ShellExecuteW("runas")`).
pub fn request_permissions() {
    permissions::request_permissions();
}

/// Request a specific permission kind (on Windows, delegates to the opt-in UAC prompt).
pub fn request_permission(kind: PermissionKind) {
    permissions::request_permission(kind);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_process_and_high_timer_resolution_are_idempotent() {
        init_process();
        init_process();

        set_high_timer_resolution(false);
        assert!(!*HIGH_TIMER_RES_ACTIVE.lock().unwrap());

        set_high_timer_resolution(true);
        assert!(*HIGH_TIMER_RES_ACTIVE.lock().unwrap());
        // Second `true` is a no-op (must not double-acquire).
        set_high_timer_resolution(true);
        assert!(*HIGH_TIMER_RES_ACTIVE.lock().unwrap());

        set_high_timer_resolution(false);
        assert!(!*HIGH_TIMER_RES_ACTIVE.lock().unwrap());
        // Second `false` is a no-op.
        set_high_timer_resolution(false);
        assert!(!*HIGH_TIMER_RES_ACTIVE.lock().unwrap());
    }
}
