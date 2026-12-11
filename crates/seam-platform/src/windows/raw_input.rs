//! Raw Input device classification (mouse vs. Windows Precision Touchpad), trackpad scroll phase
//! synthesis (`Began` / `Changed` / `Ended` with 80 ms idle timeout), and UAC/secure-desktop
//! transition tracking for long-lived grab recovery.
//!
//! All state machines in this module are pure, deterministic, and unit-tested without touching the
//! live OS cursor or input devices.

use std::ffi::c_void;
use std::mem::size_of;

use seam_proto::{MomentumPhase, PointerDevice, ScrollEvent, ScrollPhase};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_ACCESS_FLAGS,
    DESKTOP_CONTROL_FLAGS, UOI_NAME,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEHID, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{RI_MOUSE_HWHEEL, RI_MOUSE_WHEEL};

use super::inject::PRECISE_PIXELS_TO_WHEEL_DELTA;

/// USB HID Generic Desktop usage page (`0x01`) / Mouse (`0x02`) and Keyboard (`0x06`) usages.
pub(crate) const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
pub(crate) const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
pub(crate) const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;

/// USB HID Digitizer usage page (`0x0D`) / Precision Touchpad usage (`0x05`).
pub(crate) const HID_USAGE_PAGE_DIGITIZER: u16 = 0x0D;
pub(crate) const HID_USAGE_DIGITIZER_TOUCH_PAD: u16 = 0x05;

/// Idle duration (ms) after which a synthesized trackpad scroll gesture ends (`ScrollPhase::Ended`)
/// and the next trackpad scroll event begins a new gesture (`ScrollPhase::Began`).
pub(crate) const TRACKPAD_SCROLL_IDLE_MS: u32 = 80;

/// Freshness window (ms) for correlating a Raw Input Precision Touchpad report with a subsequent
/// `WH_MOUSE_LL` wheel message.
const RAW_TOUCHPAD_FRESH_MS: u32 = 150;

/// Freshness window (ms) for correlating a physical mouse `RI_MOUSE_WHEEL`/`RI_MOUSE_HWHEEL`
/// Raw Input report with a `WH_MOUSE_LL` wheel message.
const RAW_MOUSE_WHEEL_FRESH_MS: u32 = 100;

/// Freshness window (ms) during which an exact multiple-of-120 wheel delta still classifies as
/// `Trackpad` if the most recent Raw Input device was a Precision Touchpad.
const TRACKPAD_EXACT_120_FRESH_MS: u32 = 250;

/// `DESKTOP_READOBJECTS` access right for read-only desktop inspection (`OpenInputDesktop`).
const DESKTOP_READOBJECTS: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x0001);

/// Timer action requested by [`TrackpadScrollSynthesizer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScrollTimerAction {
    None,
    Arm(u32),
    Cancel,
}

/// Parsed summary of a single `WM_INPUT` Raw Input report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParsedRawInput {
    /// Physical or synthetic mouse report (`RIM_TYPEMOUSE`).
    Mouse {
        is_wheel: bool,
        has_real_device: bool,
    },
    /// Precision Touchpad HID report (`RIM_TYPEHID`, digitizer page `0x0D` / usage `0x05`).
    Touchpad { has_real_device: bool },
    /// Physical or synthetic keyboard report (`RIM_TYPEKEYBOARD`), used by the capture watchdog
    /// to detect silent `WH_KEYBOARD_LL` hook removal even while `WH_MOUSE_LL` remains active.
    Keyboard { has_real_device: bool },
}

/// Tracks the most recent physical pointer/scroll source observed via Raw Input (`WM_INPUT`) so
/// `WH_MOUSE_LL` wheel messages can be classified reliably into [`PointerDevice::Mouse`] vs.
/// [`PointerDevice::Trackpad`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RawInputTracker {
    last_device: PointerDevice,
    last_mouse_wheel_ms: Option<u32>,
    last_mouse_motion_ms: Option<u32>,
    last_trackpad_ms: Option<u32>,
}

impl RawInputTracker {
    #[inline]
    pub(crate) fn record(&mut self, report: ParsedRawInput, now_ms: u32) {
        match report {
            ParsedRawInput::Mouse {
                is_wheel,
                has_real_device,
            } => {
                // Ignore synthetic `SendInput` / PTP-emulated mouse reports (`hDevice == NULL`) so
                // they never overwrite a real Precision Touchpad classification.
                if !has_real_device {
                    return;
                }
                self.last_device = PointerDevice::Mouse;
                if is_wheel {
                    self.last_mouse_wheel_ms = Some(now_ms);
                } else {
                    self.last_mouse_motion_ms = Some(now_ms);
                }
            }
            ParsedRawInput::Touchpad { has_real_device } => {
                if !has_real_device {
                    return;
                }
                self.last_device = PointerDevice::Trackpad;
                self.last_trackpad_ms = Some(now_ms);
            }
            ParsedRawInput::Keyboard { .. } => {}
        }
    }

    /// Classify an incoming `WM_MOUSEWHEEL` / `WM_MOUSEHWHEEL` delta (`raw_delta` in `WHEEL_DELTA`
    /// units) as [`PointerDevice::Mouse`] or [`PointerDevice::Trackpad`].
    pub(crate) fn classify_wheel(&self, raw_delta: i16, now_ms: u32) -> PointerDevice {
        let recent_tp = self
            .last_trackpad_ms
            .filter(|&t| now_ms.wrapping_sub(t) <= RAW_TOUCHPAD_FRESH_MS);
        let recent_mouse_wheel = self
            .last_mouse_wheel_ms
            .filter(|&t| now_ms.wrapping_sub(t) <= RAW_MOUSE_WHEEL_FRESH_MS);

        // 1. Recent Precision Touchpad report wins unless a physical mouse wheel raw report
        //    arrived strictly more recently.
        if let Some(tp_t) = recent_tp {
            let mouse_newer = recent_mouse_wheel
                .is_some_and(|mw_t| mw_t != tp_t && mw_t.wrapping_sub(tp_t) < 0x8000_0000);
            if !mouse_newer {
                return PointerDevice::Trackpad;
            }
        }

        // 2. Recent physical mouse wheel raw report -> Mouse (even for high-resolution /
        //    free-spinning mouse wheels emitting non-multiple-of-120 deltas).
        if recent_mouse_wheel.is_some() {
            return PointerDevice::Mouse;
        }

        // 3. Non-multiple-of-120 delta with no mouse wheel raw report -> Trackpad (Precision
        //    Touchpad or third-party smooth touchpad).
        if raw_delta % 120 != 0 {
            return PointerDevice::Trackpad;
        }

        // 4. Exact multiple of 120: stay Trackpad if a Precision Touchpad was active very
        //    recently, otherwise default to Mouse.
        if self.last_device == PointerDevice::Trackpad
            && self
                .last_trackpad_ms
                .is_some_and(|t| now_ms.wrapping_sub(t) <= TRACKPAD_EXACT_120_FRESH_MS)
        {
            return PointerDevice::Trackpad;
        }

        PointerDevice::Mouse
    }

    #[cfg(test)]
    pub(crate) fn last_device(&self) -> PointerDevice {
        self.last_device
    }
}

/// Converts classified Windows wheel deltas into v0.2 [`ScrollEvent`] values and synthesizes
/// macOS-compatible `Began` / `Changed` / `Ended` gesture phases for trackpad scrolling using an
/// 80 ms idle timeout.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TrackpadScrollSynthesizer {
    gesture_active: bool,
    last_trackpad_ms: u32,
}

impl TrackpadScrollSynthesizer {
    #[inline]
    fn ended_event() -> ScrollEvent {
        ScrollEvent {
            dx: 0.0,
            dy: 0.0,
            precise: true,
            device: PointerDevice::Trackpad,
            phase: ScrollPhase::Ended,
            momentum: MomentumPhase::None,
        }
    }

    /// Process a classified wheel event (`raw_dx`, `raw_dy` in Windows `WHEEL_DELTA` units).
    ///
    /// Returns `(optional_preceding_ended, main_event, timer_action)`:
    /// - For [`PointerDevice::Trackpad`]: converts `WHEEL_DELTA` to logical pixels/points
    ///   (`/ PRECISE_PIXELS_TO_WHEEL_DELTA`), marks `precise = true`, emits `Began` after >= 80 ms
    ///   idle (or `Changed` during an active gesture), and requests an 80 ms idle timer. If a
    ///   prior gesture was still open past 80 ms (timer delayed), flushes a zero-delta `Ended`
    ///   first so phase transitions remain strictly paired.
    /// - For [`PointerDevice::Mouse`]: keeps `WHEEL_DELTA` notches verbatim (`precise = false`,
    ///   `phase = ScrollPhase::None`). If a trackpad gesture was open, flushes `Ended` first and
    ///   cancels the timer.
    pub(crate) fn on_wheel(
        &mut self,
        device: PointerDevice,
        raw_dx: i16,
        raw_dy: i16,
        now_ms: u32,
    ) -> (Option<ScrollEvent>, ScrollEvent, ScrollTimerAction) {
        if device == PointerDevice::Trackpad {
            let scale = PRECISE_PIXELS_TO_WHEEL_DELTA as f32;
            let dx = f32::from(raw_dx) / scale;
            let dy = f32::from(raw_dy) / scale;

            let (preceding_ended, phase) = if !self.gesture_active {
                self.gesture_active = true;
                (None, ScrollPhase::Began)
            } else if now_ms.wrapping_sub(self.last_trackpad_ms) >= TRACKPAD_SCROLL_IDLE_MS {
                (Some(Self::ended_event()), ScrollPhase::Began)
            } else {
                (None, ScrollPhase::Changed)
            };
            self.last_trackpad_ms = now_ms;

            let main = ScrollEvent {
                dx,
                dy,
                precise: true,
                device: PointerDevice::Trackpad,
                phase,
                momentum: MomentumPhase::None,
            };
            (
                preceding_ended,
                main,
                ScrollTimerAction::Arm(TRACKPAD_SCROLL_IDLE_MS),
            )
        } else {
            let (preceding_ended, timer_action) = if self.gesture_active {
                self.gesture_active = false;
                (Some(Self::ended_event()), ScrollTimerAction::Cancel)
            } else {
                (None, ScrollTimerAction::None)
            };
            let main = ScrollEvent {
                dx: f32::from(raw_dx),
                dy: f32::from(raw_dy),
                precise: false,
                device: PointerDevice::Mouse,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            };
            (preceding_ended, main, timer_action)
        }
    }

    /// Handle the 80 ms idle timer firing. Emits a zero-delta `ScrollPhase::Ended` event once at
    /// least 80 ms have elapsed since the last trackpad scroll event, or re-arms for the remaining
    /// duration if the timer woke slightly early.
    pub(crate) fn on_idle_timer(&mut self, now_ms: u32) -> (Option<ScrollEvent>, ScrollTimerAction) {
        if !self.gesture_active {
            return (None, ScrollTimerAction::Cancel);
        }
        let elapsed = now_ms.wrapping_sub(self.last_trackpad_ms);
        if elapsed >= TRACKPAD_SCROLL_IDLE_MS {
            self.gesture_active = false;
            (Some(Self::ended_event()), ScrollTimerAction::Cancel)
        } else {
            let remaining = (TRACKPAD_SCROLL_IDLE_MS - elapsed).max(1);
            (None, ScrollTimerAction::Arm(remaining))
        }
    }

    /// Reset gesture state (e.g. on session lock, desktop switch, or capture stop).
    pub(crate) fn reset(&mut self) -> ScrollTimerAction {
        let was_active = self.gesture_active;
        self.gesture_active = false;
        if was_active {
            ScrollTimerAction::Cancel
        } else {
            ScrollTimerAction::None
        }
    }

    #[cfg(test)]
    pub(crate) fn is_active(&self) -> bool {
        self.gesture_active
    }
}

/// Tracks transitions away from and back to the interactive `"Default"` desktop (such as UAC
/// secure desktop prompts or lock screen transitions).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct DesktopSwitchTracker {
    away_from_default: bool,
}

impl DesktopSwitchTracker {
    /// Observe whether the active input desktop is currently `"Default"`.
    ///
    /// Returns `true` on the rising edge when returning from a non-default / secure desktop back
    /// to `"Default"`, signalling that hooks and grab state should be re-asserted.
    pub(crate) fn observe(&mut self, is_default_desktop: bool) -> bool {
        if !is_default_desktop {
            self.away_from_default = true;
            false
        } else if self.away_from_default {
            self.away_from_default = false;
            true
        } else {
            false
        }
    }
}

/// Register Raw Input (`RIDEV_INPUTSINK`) on `hwnd` for mice (`0x01 / 0x02`), keyboards
/// (`0x01 / 0x06`, for `WH_KEYBOARD_LL` drop detection), and Precision Touchpads (`0x0D / 0x05`).
/// Falls back gracefully if registering the digitizer touchpad entry fails on minimal environments.
pub(crate) fn register_raw_input(hwnd: HWND) -> bool {
    let devices = [
        RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
        RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_KEYBOARD,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
        RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_DIGITIZER,
            usUsage: HID_USAGE_DIGITIZER_TOUCH_PAD,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
    ];

    // SAFETY: `devices` is a valid slice of `RAWINPUTDEVICE` with exact struct byte size and a
    // live `HWND` owned by the calling thread.
    if unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) }.is_ok() {
        return true;
    }

    tracing::debug!(
        "RegisterRawInputDevices(mouse + keyboard + touchpad) failed; retrying mouse + keyboard"
    );
    // SAFETY: Same as above for the mouse + keyboard entries.
    if unsafe { RegisterRawInputDevices(&devices[..2], size_of::<RAWINPUTDEVICE>() as u32) }.is_ok()
    {
        return true;
    }

    tracing::debug!(
        "RegisterRawInputDevices(mouse + keyboard) failed; retrying mouse-only registration"
    );
    // SAFETY: Same as above for the single mouse device entry.
    match unsafe { RegisterRawInputDevices(&devices[..1], size_of::<RAWINPUTDEVICE>() as u32) } {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(error = %err, "RegisterRawInputDevices(mouse) failed");
            false
        }
    }
}

/// Unregister Raw Input devices previously registered on the capture window.
pub(crate) fn unregister_raw_input() {
    let devices = [
        RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: HWND::default(),
        },
        RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_KEYBOARD,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: HWND::default(),
        },
        RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_DIGITIZER,
            usUsage: HID_USAGE_DIGITIZER_TOUCH_PAD,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: HWND::default(),
        },
    ];
    // SAFETY: `RIDEV_REMOVE` with null `hwndTarget` unregisters the process's raw input sinks.
    let _ = unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) };
}

/// Read and classify a `WM_INPUT` message using a zero-allocation stack fast path (falling back to
/// heap only for large HID reports > 256 bytes).
pub(crate) fn read_raw_input(lparam: LPARAM) -> Option<ParsedRawInput> {
    let handle = HRAWINPUT(lparam.0 as *mut c_void);
    let mut size: u32 = 0;

    // SAFETY: Query required buffer size first (`pData = None`).
    let query = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            None,
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if query == u32::MAX || size < size_of::<RAWINPUTHEADER>() as u32 {
        return None;
    }

    // Fast path: stack-aligned buffer covers all mouse and most touchpad HID reports.
    if (size as usize) <= 256 {
        let mut stack_buf = [0u64; 32]; // 256 bytes, 8-byte aligned
        let mut out_size = size;
        // SAFETY: `stack_buf` is 256 bytes (>= `size`) and 8-byte aligned for `RAWINPUT`.
        let got = unsafe {
            GetRawInputData(
                handle,
                RID_INPUT,
                Some(stack_buf.as_mut_ptr().cast::<c_void>()),
                &mut out_size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if got == u32::MAX || got < size_of::<RAWINPUTHEADER>() as u32 {
            return None;
        }
        // SAFETY: Buffer holds a valid `RAWINPUT` written by `GetRawInputData`.
        let raw = unsafe { &*(stack_buf.as_ptr().cast::<RAWINPUT>()) };
        return parse_raw_input_struct(raw);
    }

    // Fallback for oversized HID reports.
    let words = (size as usize).div_ceil(size_of::<u64>());
    let mut heap_buf = vec![0u64; words];
    let mut out_size = size;
    // SAFETY: `heap_buf` has at least `size` bytes and 8-byte alignment for `RAWINPUT`.
    let got = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            Some(heap_buf.as_mut_ptr().cast::<c_void>()),
            &mut out_size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if got == u32::MAX || got < size_of::<RAWINPUTHEADER>() as u32 {
        return None;
    }
    // SAFETY: Buffer holds a valid `RAWINPUT` written by `GetRawInputData`.
    let raw = unsafe { &*(heap_buf.as_ptr().cast::<RAWINPUT>()) };
    parse_raw_input_struct(raw)
}

#[inline]
fn parse_raw_input_struct(raw: &RAWINPUT) -> Option<ParsedRawInput> {
    let has_real_device = !raw.header.hDevice.0.is_null();
    if raw.header.dwType == RIM_TYPEMOUSE.0 {
        // SAFETY: `dwType == RIM_TYPEMOUSE` selects the `data.mouse` union variant.
        let flags = u32::from(unsafe { raw.data.mouse.Anonymous.Anonymous.usButtonFlags });
        let is_wheel = (flags & (RI_MOUSE_WHEEL | RI_MOUSE_HWHEEL)) != 0;
        Some(ParsedRawInput::Mouse {
            is_wheel,
            has_real_device,
        })
    } else if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
        // An overrun or unmapped raw key has no corresponding low-level keyboard event.
        let key = unsafe { raw.data.keyboard };
        (key.MakeCode != 0xff && key.VKey < 0xff)
            .then_some(ParsedRawInput::Keyboard { has_real_device })
    } else if raw.header.dwType == RIM_TYPEHID.0 {
        // Precision Touchpad (usage page 0x0D / usage 0x05) is the only HID device registered.
        Some(ParsedRawInput::Touchpad { has_real_device })
    } else {
        None
    }
}

/// Read-only query checking whether the current Windows input desktop is `"Default"` (returning
/// `false` while a UAC secure desktop or lock screen / Winlogon desktop is active).
pub(crate) fn is_input_desktop_default() -> bool {
    // SAFETY: Read-only desktop open; closed unconditionally below.
    let Ok(hdesk) =
        (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) })
    else {
        return false;
    };

    let mut name_buf = [0u16; 64];
    let mut needed = 0u32;
    // SAFETY: `hdesk` is a valid desktop handle and `name_buf` is a writable UTF-16 stack buffer.
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(hdesk.0),
            UOI_NAME,
            Some(name_buf.as_mut_ptr().cast::<c_void>()),
            (name_buf.len() * size_of::<u16>()) as u32,
            Some(&mut needed),
        )
        .is_ok()
    };

    // SAFETY: Close handle returned by `OpenInputDesktop`.
    let _ = unsafe { CloseDesktop(hdesk) };

    if !ok {
        // Handle opened fine as standard user; treat as Default if name query failed unexpectedly.
        return true;
    }

    let len = name_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(name_buf.len());
    let name = String::from_utf16_lossy(&name_buf[..len]);
    name.eq_ignore_ascii_case("Default")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_watchdog_ignores_unmapped_keys_and_overrun_reports() {
        let mut raw = RAWINPUT::default();
        raw.header.dwType = RIM_TYPEKEYBOARD.0;
        raw.data.keyboard.MakeCode = 0xff;
        assert!(parse_raw_input_struct(&raw).is_none());
        raw.data.keyboard.MakeCode = 0x1e;
        raw.data.keyboard.VKey = 0xff;
        assert!(parse_raw_input_struct(&raw).is_none());
        raw.data.keyboard.VKey = 0x41;
        assert!(matches!(parse_raw_input_struct(&raw), Some(ParsedRawInput::Keyboard { .. })));
    }

    #[test]
    fn raw_input_classifier_separates_mouse_high_res_mouse_and_touchpad() {
        let mut tracker = RawInputTracker::default();

        // Default with standard 120 notch -> Mouse (even if WH_MOUSE_LL arrives before WM_INPUT).
        assert_eq!(tracker.classify_wheel(120, 1000), PointerDevice::Mouse);
        assert_eq!(tracker.classify_wheel(-240, 1005), PointerDevice::Mouse);

        // Non-multiple-of-120 delta with NO recent mouse wheel raw report -> Trackpad.
        assert_eq!(tracker.classify_wheel(18, 1020), PointerDevice::Trackpad);

        // Real high-resolution mouse wheel (RIM_TYPEMOUSE + RI_MOUSE_WHEEL) emitting fractional
        // delta 30 -> still classified as Mouse!
        tracker.record(
            ParsedRawInput::Mouse {
                is_wheel: true,
                has_real_device: true,
            },
            1100,
        );
        assert_eq!(tracker.last_device(), PointerDevice::Mouse);
        assert_eq!(tracker.classify_wheel(30, 1105), PointerDevice::Mouse);

        // Precision Touchpad raw report -> Trackpad (even if an occasional delta is exactly 120).
        tracker.record(
            ParsedRawInput::Touchpad {
                has_real_device: true,
            },
            1200,
        );
        assert_eq!(tracker.last_device(), PointerDevice::Trackpad);
        assert_eq!(tracker.classify_wheel(24, 1210), PointerDevice::Trackpad);
        assert_eq!(tracker.classify_wheel(120, 1220), PointerDevice::Trackpad);

        // Synthetic mouse report (`hDevice == NULL`) from PTP emulation must NOT override Trackpad.
        tracker.record(
            ParsedRawInput::Mouse {
                is_wheel: true,
                has_real_device: false,
            },
            1225,
        );
        assert_eq!(tracker.last_device(), PointerDevice::Trackpad);
        assert_eq!(tracker.classify_wheel(120, 1230), PointerDevice::Trackpad);

        // Immediate switch to physical mouse wheel overrides Trackpad right away.
        tracker.record(
            ParsedRawInput::Mouse {
                is_wheel: true,
                has_real_device: true,
            },
            1240,
        );
        assert_eq!(tracker.classify_wheel(120, 1245), PointerDevice::Mouse);
    }

    #[test]
    fn trackpad_scroll_synthesizer_emits_began_changed_and_ended_after_80ms_idle() {
        let mut synth = TrackpadScrollSynthesizer::default();

        // First trackpad wheel -> Began, precise=true, converted to logical pixels (/ 3.0).
        let (pre1, ev1, act1) = synth.on_wheel(PointerDevice::Trackpad, 0, 15, 1000);
        assert_eq!(pre1, None);
        assert_eq!(
            ev1,
            ScrollEvent {
                dx: 0.0,
                dy: 5.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::Began,
                momentum: MomentumPhase::None,
            }
        );
        assert_eq!(act1, ScrollTimerAction::Arm(TRACKPAD_SCROLL_IDLE_MS));
        assert!(synth.is_active());

        // Subsequent trackpad wheel within 80 ms -> Changed, re-arms 80 ms timer.
        let (pre2, ev2, act2) = synth.on_wheel(PointerDevice::Trackpad, -9, 12, 1020);
        assert_eq!(pre2, None);
        assert_eq!(
            ev2,
            ScrollEvent {
                dx: -3.0,
                dy: 4.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::Changed,
                momentum: MomentumPhase::None,
            }
        );
        assert_eq!(act2, ScrollTimerAction::Arm(TRACKPAD_SCROLL_IDLE_MS));

        // Timer waking early at 1070 (50 ms elapsed) re-arms for remaining 30 ms without ending.
        let (early_end, early_act) = synth.on_idle_timer(1070);
        assert_eq!(early_end, None);
        assert_eq!(early_act, ScrollTimerAction::Arm(30));
        assert!(synth.is_active());

        // Timer at 1100 (80 ms elapsed) emits zero-delta Ended and cancels timer.
        let (end_ev, end_act) = synth.on_idle_timer(1100);
        assert_eq!(
            end_ev,
            Some(ScrollEvent {
                dx: 0.0,
                dy: 0.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::Ended,
                momentum: MomentumPhase::None,
            })
        );
        assert_eq!(end_act, ScrollTimerAction::Cancel);
        assert!(!synth.is_active());

        // Next trackpad scroll starts a fresh Began.
        let (pre3, ev3, _) = synth.on_wheel(PointerDevice::Trackpad, 0, -6, 1200);
        assert_eq!(pre3, None);
        assert_eq!(ev3.phase, ScrollPhase::Began);
        assert_eq!(ev3.dy, -2.0);
    }

    #[test]
    fn trackpad_scroll_synthesizer_flushes_ended_on_delayed_timer_or_mouse_switch() {
        let mut synth = TrackpadScrollSynthesizer::default();

        let _ = synth.on_wheel(PointerDevice::Trackpad, 0, 12, 2000);
        // If timer didn't fire before a new scroll arrives >= 80 ms later, flush Ended before Began.
        let (pre, ev, act) = synth.on_wheel(PointerDevice::Trackpad, 0, 18, 2100);
        assert_eq!(pre.map(|e| e.phase), Some(ScrollPhase::Ended));
        assert_eq!(ev.phase, ScrollPhase::Began);
        assert_eq!(ev.dy, 6.0);
        assert_eq!(act, ScrollTimerAction::Arm(TRACKPAD_SCROLL_IDLE_MS));

        // Switching immediately to a Mouse wheel flushes Trackpad Ended and emits Mouse notches.
        let (pre_m, ev_m, act_m) = synth.on_wheel(PointerDevice::Mouse, 0, -120, 2120);
        assert_eq!(pre_m.map(|e| e.phase), Some(ScrollPhase::Ended));
        assert_eq!(
            ev_m,
            ScrollEvent {
                dx: 0.0,
                dy: -120.0,
                precise: false,
                device: PointerDevice::Mouse,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            }
        );
        assert_eq!(act_m, ScrollTimerAction::Cancel);
        assert!(!synth.is_active());
    }

    #[test]
    fn desktop_switch_tracker_fires_only_when_returning_to_default_desktop() {
        let mut tracker = DesktopSwitchTracker::default();
        assert!(!tracker.observe(true));
        assert!(!tracker.observe(true));
        // Switch to UAC / Winlogon desktop.
        assert!(!tracker.observe(false));
        assert!(!tracker.observe(false));
        // Return to Default desktop -> triggers recovery once.
        assert!(tracker.observe(true));
        assert!(!tracker.observe(true));
    }

    #[test]
    fn read_only_input_desktop_check_succeeds_without_touching_cursor() {
        // Simply confirm the read-only desktop query executes cleanly without panicking.
        let _ = is_input_desktop_default();
    }
}
